import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { Project, Task } from '@shared/tasks.js'
import { isTrunkBlockedReason, isTrunkLeaseReason, resolveRetryCauses, resolveWorkspaceMode, trunkPolicyConflict } from '@shared/tasks.js'

/**
 * Trunk mode: a task that works in the project's own checkout, on the landing target itself.
 *
 * ⛔ Decided with the operator on t401 (2026-09-12): per-task choice over a project default; one
 * trunk task at a time; worktree landings into a busy trunk *queue* and land by themselves; a trunk
 * task is dispatched onto whatever the checkout holds and told what that is; `pull-request` cannot
 * run in the trunk; a resting trunk task keeps its lease and a settled one gives it back. Each of
 * those is a test below, against real git where git is what decides.
 */

let dir: string
let db: typeof import('./db.js')
let projects: typeof import('./projects.js')
let tasks: typeof import('./tasks.js')
let worktrees: typeof import('./worktrees.js')
let finish: typeof import('./finish.js')
let landing: typeof import('./landing.js')
let landingbase: typeof import('./landingbase.js')
let resources: typeof import('./resources.js')
let scheduler: typeof import('./scheduler.js')
let resolutions: typeof import('./resolutions.js')
let conversationland: typeof import('./conversationland.js')
let attachments: typeof import('./attachments.js')
let workers: typeof import('./workers.js')

let root: string
let project: Project

function git(cwd: string, ...args: string[]): string {
  return execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@t', ...args], {
    cwd,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore']
  }).trim()
}

function freshRepo(): string {
  const repo = mkdtempSync(join(tmpdir(), 'agentyard-trunk-repo-'))
  git(repo, 'init', '-b', 'main')
  writeFileSync(join(repo, 'a.txt'), 'one\n')
  git(repo, 'add', '.')
  git(repo, 'commit', '-m', 'first')
  return repo
}

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-trunk-'))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  projects = await import('./projects.js')
  tasks = await import('./tasks.js')
  worktrees = await import('./worktrees.js')
  finish = await import('./finish.js')
  landing = await import('./landing.js')
  landingbase = await import('./landingbase.js')
  resources = await import('./resources.js')
  scheduler = await import('./scheduler.js')
  resolutions = await import('./resolutions.js')
  conversationland = await import('./conversationland.js')
  attachments = await import('./attachments.js')
  workers = await import('./workers.js')
  db.openDb(join(dir, 'trunk.db'))
  root = freshRepo()
  project = projects.addProject({ root, name: 'trunky' })
})

beforeEach(() => {
  db.db().exec('delete from resource_claims')
  db.db().exec("update tasks set status = 'completed' where status = 'landing_queued'")
})

afterAll(() => {
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  } catch {
    // Windows file locks during cleanup
  }
})

describe('where a task works', () => {
  it('resolves task, then project, then worktree — and never trunk without a repository', () => {
    const git = { vcs: 'git' as const, config: { schema_version: 1 } }
    const trunkProject = { vcs: 'git' as const, config: { schema_version: 1, workspaces: { mode: 'trunk' as const } } }
    expect(resolveWorkspaceMode({ workspaceMode: 'inherit' }, git)).toEqual({ mode: 'worktree', source: 'default' })
    expect(resolveWorkspaceMode({ workspaceMode: 'inherit' }, trunkProject)).toEqual({ mode: 'trunk', source: 'project' })
    expect(resolveWorkspaceMode({ workspaceMode: 'worktree' }, trunkProject)).toEqual({ mode: 'worktree', source: 'task' })
    expect(resolveWorkspaceMode({ workspaceMode: 'trunk' }, git)).toEqual({ mode: 'trunk', source: 'task' })
    expect(resolveWorkspaceMode({ workspaceMode: 'trunk' }, { vcs: 'none', config: { schema_version: 1 } }).mode).toBe('worktree')
  })

  it('refuses a pull request in the trunk and nothing else', () => {
    expect(trunkPolicyConflict('pull-request')).toMatch(/needs a branch/)
    for (const p of ['await-human', 'commit-only', 'commit-and-verify', 'commit-and-merge', 'commit-and-push', 'custom', 'report-only'] as const) {
      expect(trunkPolicyConflict(p)).toBeNull()
    }
  })

  it('fixes the mode once the task has run', () => {
    const task = tasks.createTask({ title: 'pull and resolve', projectId: project.id })
    expect(tasks.setWorkspaceMode(task.id, 'trunk').workspaceMode).toBe('trunk')
    tasks.startRun({ taskId: task.id, workerId: 'w', sessionId: null, projectId: project.id, quotaUnverified: false, costModelId: null })
    expect(() => tasks.setWorkspaceMode(task.id, 'worktree')).toThrow(/already run/)
  })

  it('stores the dispatch-time trunk dirt on the run', () => {
    const task = tasks.createTask({ title: 'dirt', projectId: project.id, workspaceMode: 'trunk' })
    const run = tasks.startRun({
      taskId: task.id, workerId: 'w', sessionId: null, projectId: project.id,
      quotaUnverified: false, costModelId: null, trunkDirtyBefore: ['notes.md']
    })
    expect(tasks.requireRun(run.id).trunkDirtyBefore).toEqual(['notes.md'])
    expect(tasks.requireTask(task.id).workspaceMode).toBe('trunk')
  })

  it('refuses a project default of trunk beside a pull-request finish, in either order', () => {
    projects.setProjectPolicy(project.id, { finish: 'pull-request' })
    expect(() => projects.setProjectPolicy(project.id, { workspaceMode: 'trunk' })).toThrow(/needs a branch/)
    // Both in one save is a way out, not into, the conflict.
    projects.setProjectPolicy(project.id, { workspaceMode: 'trunk', finish: 'commit-and-merge' })
    expect(projects.requireProject(project.id).config.workspaces?.mode).toBe('trunk')
    expect(() => projects.setProjectPolicy(project.id, { finish: 'pull-request' })).toThrow(/needs a branch/)
    projects.setProjectPolicy(project.id, { workspaceMode: 'worktree' })
    // ⚠️ `worktree` is written as no key.
    expect(projects.requireProject(project.id).config.workspaces?.mode).toBeUndefined()
    // The config is a tracked file of the repository; commit it so the trunk reads clean below.
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'project config')
  })
})

describe('the trunk lease', () => {
  it('has one holder, and is a separate resource from the pool', () => {
    const a = worktrees.claimTrunk(project, 'task-a')
    expect(a).toMatchObject({ kind: 'trunk', index: 0 })
    expect(worktrees.claimTrunk(project, 'task-b')).toBeNull()
    expect(worktrees.workspaceHeldBy(project, 'task-a')?.kind).toBe('trunk')
    expect(resources.openClaims(resources.workspacePoolId(project.id))).toEqual([])
    expect(landing.trunkOccupiedBy(project, 'task-b')).toMatch(/working in the trunk/)
    expect(landing.trunkOccupiedBy(project, 'task-a')).toBeNull()
  })

  it('is given back once its task has settled, and kept while it only rests', () => {
    const resting = tasks.createTask({ title: 'resting', projectId: project.id, workspaceMode: 'trunk' })
    tasks.setStatus(resting.id, 'awaiting_human')
    expect(worktrees.claimTrunk(project, resting.id)).not.toBeNull()
    expect(scheduler.sweepTrunkLeases()).toBe(0)
    tasks.setStatus(resting.id, 'cancelled')
    // Settle immediately gives it back (t1320)
    expect(worktrees.trunkHolder(project)).toBeNull()
  })

  it('sweepTrunkLeases sweeps a stale lease when the holder settled without an active listener (t1320)', () => {
    const stale = tasks.createTask({ title: 'stale', projectId: project.id, workspaceMode: 'trunk' })
    tasks.setStatus(stale.id, 'completed')
    // Re-create an open claim directly to simulate an un-swept lease (e.g. from a crashed daemon)
    expect(worktrees.claimTrunk(project, stale.id)).not.toBeNull()
    expect(scheduler.sweepTrunkLeases()).toBe(1)
    expect(worktrees.trunkHolder(project)).toBeNull()
  })

  it('never parks the operator checkout, whoever asks', async () => {
    git(root, 'switch', '-c', 'side')
    git(root, 'switch', 'main')
    writeFileSync(join(root, 'mine.txt'), 'operator edit\n')
    expect(await worktrees.parkWorkspace(project, root)).toBeNull()
    expect(git(root, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('main')
    expect(git(root, 'status', '--porcelain')).toContain('mine.txt')
    rmSync(join(root, 'mine.txt'))
    git(root, 'branch', '-D', 'side')
  })
})

describe('what a trunk task walks into', () => {
  it('names uncommitted files, a merge in progress and its conflicts', async () => {
    const repo = freshRepo()
    const p = projects.addProject({ root: repo, name: 'merging' })
    git(repo, 'switch', '-c', 'other')
    writeFileSync(join(repo, 'a.txt'), 'theirs\n')
    git(repo, 'commit', '-am', 'theirs')
    git(repo, 'switch', 'main')
    writeFileSync(join(repo, 'a.txt'), 'ours\n')
    git(repo, 'commit', '-am', 'ours')
    try {
      git(repo, 'merge', 'other')
    } catch {
      // The conflict is the point.
    }
    writeFileSync(join(repo, 'scratch.md'), 'operator\n')

    const survey = await worktrees.surveyTrunk(p)
    expect(survey.branch).toBe('main')
    expect(survey.operation).toBe('merge')
    expect(survey.conflicted).toEqual(['a.txt'])
    expect(survey.untrackedFiles).toContain('scratch.md')

    const notice = scheduler.trunkArrivalNotice(survey, 'main')
    expect(notice).toMatch(/directly in this project's trunk checkout/)
    expect(notice).toMatch(/merge is in progress here, with conflicts in a\.txt/)
    expect(notice).toMatch(/already uncommitted when you arrived and are not yours: .*scratch\.md/)
    // On the target already: nothing to switch back from.
    expect(notice).not.toContain('Switch it back')
  })

  /**
   * ⛔ t788 ← t786 (2026-09-27): inkland-site's checkout had been left on `trailer-recut`, one commit
   * ahead of `main`. The notice said *do not switch branches … stop and ask*, and the agent spent two
   * `ask_human` round trips and a hand push reaching `main`. Trunk mode is working on the target, so
   * the switch back is authorised — never forced — and the commits it leaves behind are named.
   */
  it('authorises switching a checkout found on another branch back to the target (t788)', async () => {
    const repo = freshRepo()
    const p = projects.addProject({ root: repo, name: 'recut' })
    git(repo, 'switch', '-c', 'trailer-recut')
    writeFileSync(join(repo, 'b.txt'), 'recut\n')
    git(repo, 'add', 'b.txt')
    git(repo, 'commit', '-m', 'recut')
    writeFileSync(join(repo, 'notes.md'), 'operator\n')

    const survey = await worktrees.surveyTrunk(p)
    expect(survey.branch).toBe('trailer-recut')
    expect(survey.aheadOfTarget).toBe(1)

    const notice = scheduler.trunkArrivalNotice(survey, 'main')
    expect(notice).toContain('`main` is your branch')
    expect(notice).toContain('The checkout is on `trailer-recut`, not `main`. Switch it back')
    expect(notice).toContain('`git switch main`')
    expect(notice).toMatch(/Never add `--force` or `--discard-changes`/)
    expect(notice).toContain('`trailer-recut` has 1 commit(s) that `main` does not')
    expect(notice).toMatch(/never by rewriting either branch/)
    // ⛔ The words that paralysed t786 are gone: the switch to the target is not forbidden, and an
    //    off-target checkout is not by itself a reason to stop.
    expect(notice).not.toMatch(/Do not create, switch or delete branches/)
    expect(notice).not.toMatch(/Do not commit there; if your task does not say otherwise, stop and ask/)
    // ⚠️ Still forbidden: every other branch operation.
    expect(notice).toContain('switch to any branch but `main`')
    expect(notice).toContain('do not stash, and do not reset')

    // What the notice promises is what git does: the switch carries the uncommitted file across and
    // leaves the other branch holding its commit.
    git(repo, 'switch', 'main')
    expect(git(repo, 'status', '--porcelain')).toContain('notes.md')
    expect(git(repo, 'rev-list', '--count', 'main..trailer-recut')).toBe('1')
    expect((await worktrees.surveyTrunk(p)).aheadOfTarget).toBe(0)
  })

  it('names no commits ahead when the other branch holds nothing the target lacks', async () => {
    const repo = freshRepo()
    const p = projects.addProject({ root: repo, name: 'level' })
    git(repo, 'switch', '-c', 'level-with-main')
    const survey = await worktrees.surveyTrunk(p)
    expect(survey.aheadOfTarget).toBe(0)
    const notice = scheduler.trunkArrivalNotice(survey, 'main')
    expect(notice).toContain('`git switch main`')
    expect(notice).not.toContain('does not.')
  })

  it('says a detached HEAD is switched back the same way', () => {
    const notice = scheduler.trunkArrivalNotice(
      { branch: null, dirtyFiles: [], untrackedFiles: [], operation: null, conflicted: [], aheadOfTarget: 0 },
      'main'
    )
    expect(notice).toContain('The checkout is on a detached HEAD, not `main`. Switch it back')
  })

  it('does not ask for a switch git would refuse, mid-operation on another branch', () => {
    const notice = scheduler.trunkArrivalNotice(
      { branch: 'feature', dirtyFiles: ['a.txt'], untrackedFiles: [], operation: 'rebase', conflicted: ['a.txt'], aheadOfTarget: 2 },
      'main'
    )
    expect(notice).not.toContain('Switch it back')
    expect(notice).toContain('in the middle of the operation below')
    expect(notice).toContain('If finishing it is not your task, stop and ask')
    expect(notice).toMatch(/rebase is in progress here, with conflicts in a\.txt/)
  })
})

describe('what a worktree task is told about where it is', () => {
  it('names both directories and the branch that connects them', () => {
    const notice = scheduler.worktreeArrivalNotice(
      'C:\\Dev\\warmstart_workspaces\\ws1',
      'C:\\Dev\\warmstart',
      'warmstart/t446-x',
      'main'
    )
    expect(notice).toContain('C:\\Dev\\warmstart_workspaces\\ws1')
    expect(notice).toContain('not its main checkout, which lives at `C:\\Dev\\warmstart`')
    expect(notice).toContain('warmstart/t446-x` lands')
    expect(notice).toContain('onto `main`')
  })

  it('still says where the target lives for a task with no branch of its own', () => {
    const notice = scheduler.worktreeArrivalNotice('C:\\ws1', 'C:\\repo', null, 'main')
    expect(notice).toContain('Your work lands onto `main`')
  })
})

describe('landing a trunk task', () => {
  it('verifies in place for every level that would move work, and keeps the others', () => {
    const t = { landingTarget: null, workspaceMode: 'trunk' as const }
    expect(landingbase.landingStrategyIdFor(project, 'commit-and-merge', t)).toBe('trunk')
    expect(landingbase.landingStrategyIdFor(project, 'commit-and-push', t)).toBe('trunk')
    expect(landingbase.landingStrategyIdFor(project, 'commit-and-verify', t)).toBe('trunk')
    expect(landingbase.landingStrategyIdFor(project, 'commit-only', t)).toBe('leave-branch')
    expect(landingbase.landingStrategyIdFor(project, 'commit-and-merge', { landingTarget: null, workspaceMode: 'worktree' })).toBe('merge-local')
    expect(landingbase.landingBaseFor(project, 'commit-and-push', true, t)).toBe('main')
  })
})

describe('a busy trunk queues a worktree landing', () => {
  it('reports a trunk task as occupying the trunk before git status is asked', async () => {
    const holder = tasks.createTask({ title: 'in the trunk', projectId: project.id, workspaceMode: 'trunk' })
    worktrees.claimTrunk(project, holder.id)
    const branchTask = tasks.createTask({ title: 'worktree work', projectId: project.id })
    const verdict = await landing.mergeLocal.canLand({
      project,
      task: branchTask,
      workspacePath: root,
      branch: 'warmstart/t1-x',
      policy: 'commit-and-merge'
    })
    expect(verdict.ok).toBe(false)
    expect(verdict.trunkBusy).toBe(true)
    expect(verdict.reason).toMatch(new RegExp(`t${holder.seq} is working in the trunk`))
  })

  it('queues rather than resting at a person when the checkout is dirty', async () => {
    writeFileSync(join(root, 'wip.txt'), 'operator\n')
    try {
      expect(await landing.trunkNotReady(root, 'main')).toMatch(/uncommitted file/)
    } finally {
      rmSync(join(root, 'wip.txt'))
    }
    expect(await landing.trunkNotReady(root, 'main')).toBeNull()
  })

  it('resolves taskOfSession when trunk claim holder is a session ID', async () => {
    const holder = tasks.createTask({ title: 'session holder trunk task', projectId: project.id, workspaceMode: 'trunk' })
    const claim = worktrees.claimTrunk(project, holder.id)
    expect(claim).not.toBeNull()
    const sessionId = 'session-' + holder.id
    tasks.startRun({ taskId: holder.id, projectId: project.id, sessionId, workerId: 'w1', quotaUnverified: false, costModelId: 'claude-3-5-sonnet' })
    resources.reassignClaim(claim!.claimId, sessionId)

    const branchTask = tasks.createTask({ title: 'worktree branch task', projectId: project.id })
    const verdict = await landing.mergeLocal.canLand({
      project,
      task: branchTask,
      workspacePath: root,
      branch: 'warmstart/t1-y',
      policy: 'commit-and-merge'
    })
    expect(verdict.ok).toBe(false)
    expect(verdict.trunkBusy).toBe(true)
    expect(verdict.reason).toMatch(new RegExp(`t${holder.seq} is working in the trunk`))
  })

  it('does not self-block when checking trunk occupancy for the holder task itself', async () => {
    const holder = tasks.createTask({ title: 'self trunk task', projectId: project.id, workspaceMode: 'trunk' })
    const claim = worktrees.claimTrunk(project, holder.id)
    expect(claim).not.toBeNull()
    const sessionId = 'session-' + holder.id
    tasks.startRun({ taskId: holder.id, projectId: project.id, sessionId, workerId: 'w1', quotaUnverified: false, costModelId: 'claude-3-5-sonnet' })
    resources.reassignClaim(claim!.claimId, sessionId)

    expect(landing.trunkOccupiedBy(project, holder.id)).toBeNull()
  })

  it('cleans up stale lease and reports trunk free when holder task has settled', async () => {
    const holder = tasks.createTask({ title: 'settling trunk task', projectId: project.id, workspaceMode: 'trunk' })
    const claim = worktrees.claimTrunk(project, holder.id)
    expect(claim).not.toBeNull()
    const sessionId = 'session-' + holder.id
    const run = tasks.startRun({ taskId: holder.id, projectId: project.id, sessionId, workerId: 'w1', quotaUnverified: false, costModelId: 'claude-3-5-sonnet' })
    resources.reassignClaim(claim!.claimId, sessionId)

    tasks.finishRun(run.id, 'completed')
    tasks.setStatus(holder.id, 'completed')

    expect(landing.trunkOccupiedBy(project, 'other-task-id')).toBeNull()
    expect(worktrees.trunkHolder(project)).toBeNull()
  })

  it('retries queued landings once the trunk is free', async () => {
    const queuedTask = tasks.createTask({
      title: 'queued work',
      projectId: project.id
    })
    tasks.setTaskBranch(queuedTask.id, 'warmstart/t-queued', 1)
    tasks.setStatus(queuedTask.id, 'landing_queued')

    const started = await resolutions.retryQueuedLandings()
    expect(started).toBe(1)
  })

  it('frees trunk lease and starts queued landings immediately when trunk task settles (t1320)', async () => {
    resolutions.forgetTrunkHolds()
    const testRepo = freshRepo()
    const testProject = projects.addProject({ root: testRepo, name: 'trunky-t1320' })
    const holder = tasks.createTask({ title: 'occupant', projectId: testProject.id, workspaceMode: 'trunk' })
    worktrees.claimTrunk(testProject, holder.id)
    expect(worktrees.trunkHolder(testProject)).not.toBeNull()

    const queuedTask = tasks.createTask({
      title: 'queued work 2',
      projectId: testProject.id
    })
    tasks.setTaskBranch(queuedTask.id, 'warmstart/t-queued2', 1)
    tasks.setStatus(queuedTask.id, 'landing_queued', {
      holdReason: `the trunk is not ready to receive this: t${holder.seq} is working in the trunk. It will land by itself once the trunk is free.`
    })

    // Settle holder. WITHOUT waiting for tick:
    tasks.setStatus(holder.id, 'completed')

    // Lease must be freed immediately
    expect(worktrees.trunkHolder(testProject)).toBeNull()

    // Queued landing must have been retried immediately (it leaves the hold waiting for holder)
    const deadline = Date.now() + 3000
    let updated = tasks.getTask(queuedTask.id)!
    while ((updated.holdReason ?? '').includes(`t${holder.seq} is working in the trunk`) && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20))
      updated = tasks.getTask(queuedTask.id)!
    }
    expect(updated.holdReason ?? '').not.toContain(`t${holder.seq} is working in the trunk`)
  })

  it('frees trunk lease held by session immediately when task settles (t1320)', () => {
    const testRepo = freshRepo()
    const testProject = projects.addProject({ root: testRepo, name: 'trunky-session-1320' })
    const holder = tasks.createTask({ title: 'session holder', projectId: testProject.id, workspaceMode: 'trunk' })
    const claim = worktrees.claimTrunk(testProject, holder.id)
    expect(claim).not.toBeNull()
    const sessionId = 'session-' + holder.id
    tasks.startRun({ taskId: holder.id, projectId: testProject.id, sessionId, workerId: 'w1', quotaUnverified: false, costModelId: 'claude-3-5-sonnet' })
    resources.reassignClaim(claim!.claimId, sessionId)

    // Complete task
    tasks.setStatus(holder.id, 'completed')

    // Lease is freed immediately on settlement
    expect(worktrees.trunkHolder(testProject)).toBeNull()
  })

  it('sweepTrunkLeases frees stale session lease even if task settled prior to daemon run (t1320)', () => {
    const testRepo = freshRepo()
    const testProject = projects.addProject({ root: testRepo, name: 'trunky-stale-1320' })
    const holder = tasks.createTask({ title: 'session holder prior', projectId: testProject.id, workspaceMode: 'trunk' })
    tasks.setStatus(holder.id, 'completed')
    const claim = worktrees.claimTrunk(testProject, holder.id)
    expect(claim).not.toBeNull()
    const sessionId = 'session-prior-' + holder.id
    resources.reassignClaim(claim!.claimId, sessionId)

    // sweepTrunkLeases must recognize the task from the session ID and free it
    expect(scheduler.sweepTrunkLeases()).toBe(1)
    expect(worktrees.trunkHolder(testProject)).toBeNull()
  })

  it('serializes queued landings per project so pool members are not wasted (t1320)', async () => {
    resolutions.forgetTrunkHolds()
    const testRepo = freshRepo()
    const testProject = projects.addProject({ root: testRepo, name: 'trunky-serialize-1320' })
    const q1 = tasks.createTask({ title: 'q1', projectId: testProject.id })
    tasks.setTaskBranch(q1.id, 'warmstart/t-q1', 1)
    tasks.setStatus(q1.id, 'landing_queued')

    const q2 = tasks.createTask({ title: 'q2', projectId: testProject.id })
    tasks.setTaskBranch(q2.id, 'warmstart/t-q2', 1)
    tasks.setStatus(q2.id, 'landing_queued')

    // First call starts q1 only
    const started = await resolutions.retryQueuedLandings()
    expect(started).toBe(1)

    // Second call while q1 is in flight starts 0
    expect(await resolutions.retryQueuedLandings()).toBe(0)
  })

  /**
   * A queued landing blocked by the operator's own checkout, which nothing in the fleet can clear.
   *
   * ⭐ **t614 (autotrade, 2026-09-22) is the measurement.** It reported complete at 19:42:19Z with
   * one real commit on its branch; `mergeLocal`'s preflight found 16 uncommitted files in
   * `C:\Dev\autotrade`, dated 2026-08-12 — five weeks before the project was registered, so the
   * operator's own — and it went to `landing_queued` with `assignee: null`. Two hours later the
   * daemon log had no further line about it: the tick rewrote the identical hold reason for ever,
   * and nothing anywhere asked the one person who could clear it. A held status with no ender.
   */
  describe('a queued landing waiting on the operator\'s own checkout (t614)', () => {
    /** The sentence `trunkNotReady` really writes, so these tests cannot drift from it. */
    async function dirtyTrunkReason(): Promise<string> {
      return (await landing.trunkNotReady(root, 'main')) ?? ''
    }

    function queued(title: string): Task {
      const task = tasks.createTask({ title, projectId: project.id })
      tasks.setTaskBranch(task.id, `warmstart/t${task.seq}-queued`, 1)
      tasks.setStatus(task.id, 'landing_queued')
      return tasks.getTask(task.id)!
    }

    beforeEach(() => {
      resolutions.forgetTrunkHolds()
    })

    it('classifies a dirty trunk as trunkBlocked rather than uncommitted (t614)', async () => {
      // ⛔ Must never misclassify as `uncommitted` (which would tell the agent to commit on its
      // own already-clean branch), and instead classifies as `trunkBlocked` so the agent gets
      // trunk-checkout recovery instructions and directory access.
      writeFileSync(join(root, 'wip.txt'), 'operator\n')
      try {
        const reason = await dirtyTrunkReason()
        expect(reason).toMatch(/uncommitted file\(s\) in it/)
        expect(isTrunkBlockedReason(reason)).toBe(true)
        expect(isTrunkLeaseReason(reason)).toBe(false)
        expect(resolveRetryCauses({ holdReason: reason })).toEqual(['trunkBlocked'])
      } finally {
        rmSync(join(root, 'wip.txt'))
      }
    })

    it('waits out the grace period, then hands the landing to the person who can clear it', async () => {
      writeFileSync(join(root, 'wip.txt'), 'operator\n')
      const task = queued('blocked on a dirty trunk')
      try {
        const t0 = 1_000_000

        // First sighting: still a queue, and the reason says so.
        expect(await resolutions.retryQueuedLandings(t0)).toBe(0)
        expect(tasks.getTask(task.id)?.status).toBe('landing_queued')
        expect(tasks.getTask(task.id)?.holdReason).toMatch(/it will land by itself once the trunk is free/i)

        // Still inside the grace period: nobody is bothered yet.
        expect(await resolutions.retryQueuedLandings(t0 + scheduler.STANDING_HOLD_GRACE_MS - 1)).toBe(0)
        expect(tasks.getTask(task.id)?.status).toBe('landing_queued')

        // Past it: handed over, and the promise it can no longer keep is withdrawn.
        expect(await resolutions.retryQueuedLandings(t0 + scheduler.STANDING_HOLD_GRACE_MS + 1)).toBe(0)
        const handed = tasks.getTask(task.id)!
        expect(handed.status).toBe('awaiting_human')
        expect(handed.assignee).toBe('human')
        expect(handed.holdReason).toMatch(/Resolve & retry/)
        expect(handed.holdReason).toMatch(/Retry landing/)
        expect(handed.holdReason).not.toMatch(/land by itself/i)
        // ⛔ Classifies strictly as `trunkBlocked`, never as the agent's own uncommitted branch.
        expect(resolveRetryCauses(handed)).toEqual(['trunkBlocked'])
        expect(isTrunkBlockedReason(handed.holdReason)).toBe(true)

        const said = tasks.messagesFor(task.id).map((m) => m.text).join('\n')
        expect(said).toMatch(/Waiting on the trunk checkout/)
        expect(tasks.messagesFor(task.id).some((m) => (m.detail ?? '').includes(root))).toBe(true)
      } finally {
        rmSync(join(root, 'wip.txt'))
      }
    })

    it('never hands over while the block is a trunk lease, which ends by itself', async () => {
      const holder = tasks.createTask({ title: 'in the trunk', projectId: project.id, workspaceMode: 'trunk' })
      worktrees.claimTrunk(project, holder.id)
      const task = queued('behind a trunk task')
      try {
        const t0 = 2_000_000
        for (const at of [t0, t0 + scheduler.STANDING_HOLD_GRACE_MS * 2, t0 + scheduler.STANDING_HOLD_GRACE_MS * 10]) {
          expect(await resolutions.retryQueuedLandings(at)).toBe(0)
          expect(tasks.getTask(task.id)?.status).toBe('landing_queued')
        }
        expect(tasks.getTask(task.id)?.holdReason).toMatch(new RegExp(`t${holder.seq} is working in the trunk`))
      } finally {
        tasks.setStatus(holder.id, 'completed')
        db.db().exec('delete from resource_claims')
      }
    })

    it('restarts the clock when the kind of blockage changes, not when the file list does', async () => {
      const task = queued('one file, then two')
      writeFileSync(join(root, 'wip.txt'), 'operator\n')
      try {
        const t0 = 3_000_000
        expect(await resolutions.retryQueuedLandings(t0)).toBe(0)
        // ⛔ The ledger keys on *what kind* of thing is in the way. Keyed on the sentence, an
        // operator typing in their own checkout would reset the clock on every save and never be
        // asked anything — the file count and the five names it prints both change.
        writeFileSync(join(root, 'wip2.txt'), 'more\n')
        expect(await resolutions.retryQueuedLandings(t0 + scheduler.STANDING_HOLD_GRACE_MS + 1)).toBe(0)
        expect(tasks.getTask(task.id)?.status).toBe('awaiting_human')
      } finally {
        rmSync(join(root, 'wip.txt'), { force: true })
        rmSync(join(root, 'wip2.txt'), { force: true })
      }
    })

    it('forgets the hold and lands as usual the moment the trunk is clean', async () => {
      writeFileSync(join(root, 'wip.txt'), 'operator\n')
      const task = queued('cleaned up in time')
      try {
        const t0 = 4_000_000
        expect(await resolutions.retryQueuedLandings(t0)).toBe(0)
        rmSync(join(root, 'wip.txt'))
        expect(await resolutions.retryQueuedLandings(t0 + scheduler.STANDING_HOLD_GRACE_MS + 1)).toBe(1)
        expect(tasks.getTask(task.id)?.status).toBe('landing_queued')
      } finally {
        rmSync(join(root, 'wip.txt'), { force: true })
      }
    })
  })

  it('moves task to awaiting_human if trunk cannot be read', async () => {
    const brokenDir = mkdtempSync(join(tmpdir(), 'agentyard-broken-'))
    const brokenProject = projects.addProject({ root: brokenDir, name: 'broken' })
    rmSync(brokenDir, { recursive: true, force: true })

    const queuedTask = tasks.createTask({
      title: 'queued on broken',
      projectId: brokenProject.id
    })
    tasks.setTaskBranch(queuedTask.id, 'warmstart/t-broken', 1)
    tasks.setStatus(queuedTask.id, 'landing_queued')

    const started = await resolutions.retryQueuedLandings()
    expect(started).toBe(0)
    const reloaded = tasks.getTask(queuedTask.id)
    expect(reloaded?.status).toBe('awaiting_human')
    expect(reloaded?.holdReason).toMatch(/the trunk could not be read/)
  })
})

describe('the trunk finish ladder', () => {
  const base = (over: Partial<Parameters<typeof finish.decideTrunkFinish>[0]> = {}) => ({
    task: { ...tasks.createTask({ title: 'ladder', projectId: project.id, workspaceMode: 'trunk' }), finishAskedAt: null } as Task,
    project,
    policy: 'commit-and-merge' as const,
    instruction: null,
    target: 'main',
    survey: { branch: 'main', dirtyFiles: [], untrackedFiles: [], operation: null, conflicted: [] },
    dirtyBefore: [],
    commitsThisRun: 1,
    hasChecks: true,
    ...over
  })

  it('asks once to finish an operation left in progress, then hands it to a person', () => {
    const input = base({ survey: { branch: 'main', dirtyFiles: ['a.txt'], untrackedFiles: [], operation: 'merge', conflicted: ['a.txt'] } })
    expect(finish.decideTrunkFinish(input).kind).toBe('ask-agent')
    expect(finish.decideTrunkFinish({ ...input, task: { ...input.task, finishAskedAt: 1 } }).kind).toBe('await-human')
  })

  it('does not count the operator files as the agent loose ends', () => {
    const input = base({
      survey: { branch: 'main', dirtyFiles: ['notes.md'], untrackedFiles: ['new.ts'], operation: null, conflicted: [] },
      dirtyBefore: ['notes.md']
    })
    const decision = finish.decideTrunkFinish(input)
    expect(decision.kind).toBe('ask-agent')
    expect(decision.kind === 'ask-agent' && decision.instruction).toMatch(/new\.ts/)
    expect(decision.kind === 'ask-agent' && decision.instruction).not.toMatch(/notes\.md/)
    expect(finish.decideTrunkFinish({ ...input, survey: { ...input.survey, untrackedFiles: [] } }).kind).toBe('land')
  })

  it('has no tripwire: nothing committed is simply done', () => {
    expect(finish.decideTrunkFinish(base({ commitsThisRun: 0 })).kind).toBe('done')
  })

  // ⛔ t788: the switch back is the agent's to make, so it is asked for once before a person is.
  it('asks once to switch a trunk left off its target back, then hands it to a person', () => {
    const input = base({ survey: { branch: 'feature', dirtyFiles: [], untrackedFiles: [], operation: null, conflicted: [] } })
    const first = finish.decideTrunkFinish(input)
    expect(first.kind).toBe('ask-agent')
    expect(first.kind === 'ask-agent' && first.instruction).toContain('`git switch main`, never forced')
    expect(first.kind === 'ask-agent' && first.instruction).toMatch(/If you committed on `feature`, then bring those commits onto `main`/)
    const second = finish.decideTrunkFinish({ ...input, task: { ...input.task, finishAskedAt: 1 } })
    expect(second.kind).toBe('await-human')
    expect(second.kind === 'await-human' && second.reason).toMatch(/still elsewhere after the agent was asked to switch back. Nothing was moved/)
    // A detached HEAD reads the same way.
    const detached = finish.decideTrunkFinish(base({ survey: { branch: null, dirtyFiles: [], untrackedFiles: [], operation: null, conflicted: [] } }))
    expect(detached.kind === 'ask-agent' && detached.instruction).toContain('The trunk checkout is on a detached HEAD')
  })

  it('asks about an operation in progress before the branch, since git will not switch mid-operation', () => {
    const d = finish.decideTrunkFinish(base({ survey: { branch: 'feature', dirtyFiles: [], untrackedFiles: [], operation: 'rebase', conflicted: [] } }))
    expect(d.kind === 'ask-agent' && d.instruction).toMatch(/rebase is still in progress/)
  })

  it('maps the levels: wait, stop, verify, and merge/push even when no checks are declared (t1481)', () => {
    expect(finish.decideTrunkFinish(base({ policy: 'await-human' })).kind).toBe('await-human')
    expect(finish.decideTrunkFinish(base({ policy: 'commit-only' })).kind).toBe('done')
    expect(finish.decideTrunkFinish(base({ policy: 'commit-and-verify' })).kind).toBe('land')
    expect(finish.decideTrunkFinish(base({ policy: 'commit-and-push' })).kind).toBe('land')
    expect(finish.decideTrunkFinish(base({ policy: 'commit-and-push', hasChecks: false })).kind).toBe('land')
    expect(finish.decideTrunkFinish(base({ policy: 'pull-request' })).kind).toBe('await-human')
    // ⚠️ Unknown commit count is not "nothing": it still verifies.
    expect(finish.decideTrunkFinish(base({ commitsThisRun: null })).kind).toBe('land')
  })

  it('never asks a report-only task to take commits back off the trunk', () => {
    expect(finish.decideTrunkFinish(base({ policy: 'report-only', commitsThisRun: 0 })).kind).toBe('done')
    expect(finish.decideTrunkFinish(base({ policy: 'report-only', commitsThisRun: 2 })).kind).toBe('await-human')
  })
})

describe('what the Commit button asks of a trunk conversation (t649)', () => {
  it('names the target and no task branch, and reads the trunk while the conversation rests', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'trunk-chat' })
    const task = tasks.createTask({ title: 'Chat in the trunk', kind: 'conversation', status: 'ready', projectId: home.id, workspaceMode: 'trunk' })
    tasks.setStatus(task.id, 'awaiting_human')
    writeFileSync(join(repo, 'a.txt'), 'changed\n')

    // ⚠️ No lease held and no branch: the trunk itself is the reading, not "has no branch".
    const pending = await resolutions.pendingWorkFor(task.id)
    expect(pending.supported).toBe(true)
    expect(pending.branch).toBe('main')
    expect(pending.hasDiff).toBe(true)

    await expect(resolutions.commitConversation(task.id, 'commit-and-verify')).resolves.toEqual({ ok: true })
    const asked = tasks.messagesFor(task.id).filter((m) => m.role === 'human').at(-1)?.text ?? ''
    expect(asked).toContain('directly on `main` in the trunk')
    expect(asked).not.toContain('warmstart/')
    expect(asked).not.toContain('squash them')
    expect(tasks.requireTask(task.id).branch).toBeNull()
  })

  /**
   * ⛔ t788 ← t786: the card read *"Could not read this task's workspace (… the trunk is not on
   * `main`) — Commit checks the branch out again"*. The checkout had been read fine, and nothing
   * checks a branch out for a trunk task. It now says where the checkout is, and the Commit it
   * offers tells the agent to switch back.
   */
  it('says where an off-target checkout is, rather than that it could not be read (t788)', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'trunk-chat-off' })
    const task = tasks.createTask({ title: 'Chat off target', kind: 'conversation', status: 'ready', projectId: home.id, workspaceMode: 'trunk' })
    tasks.setStatus(task.id, 'awaiting_human')
    git(repo, 'switch', '-c', 'trailer-recut')
    writeFileSync(join(repo, 'a.txt'), 'changed\n')

    const pending = await resolutions.pendingWorkFor(task.id)
    expect(pending.supported).toBe(false)
    expect(pending.trunkOffTarget).toEqual({ branch: 'trailer-recut', target: 'main' })
    expect(pending.reason).toBe('this conversation works on `main` in the trunk, and the checkout is on `trailer-recut`')
    expect(pending.reason).not.toMatch(/could not/i)

    await expect(resolutions.commitConversation(task.id, 'commit-and-verify')).resolves.toEqual({ ok: true })
    const asked = tasks.messagesFor(task.id).filter((m) => m.role === 'human').at(-1)?.text ?? ''
    expect(asked).toContain('If the checkout is on another branch, `git switch main` first (never forced')
    expect(asked).not.toContain('do not create or switch to one')

    git(repo, 'switch', 'main')
    const back = await resolutions.pendingWorkFor(task.id)
    expect(back.supported).toBe(true)
    expect(back.trunkOffTarget).toBeUndefined()
  })

  it('does not report a worktree conversation as off target', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'worktree-chat' })
    const task = tasks.createTask({ title: 'Chat in a worktree', kind: 'conversation', status: 'ready', projectId: home.id })
    tasks.setStatus(task.id, 'awaiting_human')
    git(repo, 'switch', '-c', 'elsewhere')
    expect((await resolutions.pendingWorkFor(task.id)).trunkOffTarget).toBeUndefined()
  })

  it('refuses a pull request up front, which a trunk conversation cannot open', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'trunk-chat-pr' })
    const task = tasks.createTask({ title: 'PR from trunk', kind: 'conversation', status: 'ready', projectId: home.id, workspaceMode: 'trunk' })
    tasks.setStatus(task.id, 'awaiting_human')
    writeFileSync(join(repo, 'a.txt'), 'changed\n')
    const answer = await resolutions.commitConversation(task.id, 'pull-request')
    expect(answer.ok).toBe(false)
    expect(answer.reason).toMatch(/works in the trunk: a pull request needs a branch/)
  })
})

/**
 * ⛔ t788 ← t786: `land_work` refused a trunk conversation on `trailer-recut` with *"nothing of this
 * conversation's to verify there"*, and the agent — told never to switch branches — asked the
 * operator for leave to push by hand. The refusal now says how to get back, moves nothing itself, and
 * the same call lands once the checkout is on the target.
 */
describe('land_work in a trunk left on another branch (t788)', () => {
  it('refuses with the switch that fixes it, moves nothing, and lands after the switch', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'trunk-land-off' })
    const task = tasks.createTask({ title: 'Land from trunk', kind: 'conversation', status: 'ready', projectId: home.id, workspaceMode: 'trunk' })
    tasks.setStatus(task.id, 'awaiting_human')
    git(repo, 'switch', '-c', 'trailer-recut')
    writeFileSync(join(repo, 'b.txt'), 'recut\n')
    git(repo, 'add', 'b.txt')
    git(repo, 'commit', '-m', 'recut')
    const recut = git(repo, 'rev-parse', 'HEAD')
    const mainBefore = git(repo, 'rev-parse', 'main')

    const refused = await conversationland.landConversationWork(task.id, { finishPolicy: 'commit-and-verify' })
    expect(refused.ok).toBe(false)
    const reason = refused.ok ? '' : refused.reason
    expect(reason).toContain('the trunk checkout is on `trailer-recut`, not `main`, so nothing was verified or pushed')
    expect(reason).toContain('run `git switch main` in the trunk (never forced)')
    expect(reason).not.toContain('nothing of this conversation')
    // ⛔ The tool never switches the operator's checkout itself.
    expect(git(repo, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('trailer-recut')
    expect(git(repo, 'rev-parse', 'main')).toBe(mainBefore)

    // What the agent is now authorised to do: switch back and bring the commit across.
    git(repo, 'switch', 'main')
    git(repo, 'merge', '--ff-only', 'trailer-recut')
    const landed = await conversationland.landConversationWork(task.id, { finishPolicy: 'commit-and-verify' })
    expect(landed).toEqual({ ok: true, landedSha: recut, target: 'main' })
    expect(git(repo, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('main')
    // ⚠️ The branch it left is untouched — nothing of the operator's is deleted.
    expect(git(repo, 'rev-parse', 'trailer-recut')).toBe(recut)
  })

  it('says the same from the trunk strategy, which the operator’s Land and a finish reach', async () => {
    const repo = freshRepo()
    const home = projects.addProject({ root: repo, name: 'trunk-canland-off' })
    const task = tasks.createTask({ title: 'canLand', projectId: home.id, workspaceMode: 'trunk' })
    git(repo, 'switch', '-c', 'side')
    const answer = await landing.trunkLanding.canLand({ project: home, task, policy: 'commit-and-verify' } as never)
    expect(answer.ok).toBe(false)
    expect(answer.reason).toBe('the trunk has `side` checked out rather than `main` — switch it back with `git switch main` and land again')
    // ⚠️ Still classified as the wrong-branch refusal it always was.
    expect(isTrunkBlockedReason(answer.reason ?? '')).toBe(true)
  })
})

describe('agent recovery and continuation for blocked trunk landings (t1444)', () => {
  beforeEach(() => {
    resolutions.forgetTrunkHolds()
  })

  it('wakes a landing_queued task when a human replies and grants project.root for trunk blockers', async () => {
    const repo = freshRepo()
    const proj = projects.addProject({ root: repo, name: 'trunk-reply-wake' })
    const task = tasks.createTask({ title: 'Fix blocked landing', projectId: proj.id })
    const branch = `warmstart/t${task.seq}-reply-wake`
    tasks.setTaskBranch(task.id, branch, 1)
    // Deliver initial prompt so follow-up stands on its own.
    const opening = tasks.messagesFor(task.id)[0]!
    tasks.markDelivered([opening.id])

    const dirtyReason =
      'the trunk is not ready to receive this: the trunk has 6 uncommitted file(s) in it ' +
      '(0 modified/tracked, 6 untracked): src/newsroom.egg-info/PKG-INFO. It will land by itself once the trunk is free.'
    tasks.setStatus(task.id, 'landing_queued', { assignee: null, holdReason: dirtyReason })

    // Prime the hold timer before the human replies, so we prove continuing clears it too.
    writeFileSync(join(repo, 'wip.txt'), 'dirty\n')
    expect(await resolutions.retryQueuedLandings(1_000_000)).toBe(0)

    tasks.addMessage(task.id, 'human', 'Can you fix the trunk issue?')
    expect(scheduler.continueTask(task.id)).toBe('requeued')

    const updated = tasks.requireTask(task.id)
    expect(updated.status).toBe('ready')
    expect(updated.holdReason).toBeNull()
    expect(attachments.grantedDirsFor(task.id)).toContain(repo)

    const notice = scheduler.worktreeArrivalNotice(join(dir, 'ws1'), repo, branch, 'main', undefined, true)
    expect(notice).toContain('granted writable access for trunk-landing recovery')
    expect(scheduler.worktreeArrivalNotice(join(dir, 'ws1'), repo, branch, 'main')).not.toContain(
      'granted writable access'
    )
  })

  it('does not grant project.root when continuing a task queued behind another task trunk lease', () => {
    const repo = freshRepo()
    const proj = projects.addProject({ root: repo, name: 'trunk-lease-reply' })
    const holder = tasks.createTask({ title: 'holder', projectId: proj.id, workspaceMode: 'trunk' })
    const task = tasks.createTask({ title: 'waiting behind holder', projectId: proj.id })
    tasks.setStatus(task.id, 'landing_queued', {
      assignee: null,
      holdReason: `the trunk is not ready to receive this: t${holder.seq} is working in the trunk. It will land by itself once the trunk is free.`
    })
    tasks.addMessage(task.id, 'human', 'Status check')
    expect(scheduler.continueTask(task.id)).toBe('requeued')
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(attachments.grantedDirsFor(task.id)).toEqual([])
  })

  it('reconcileTasks and retryQueuedLandings wake trunk-held tasks carrying undelivered human replies', async () => {
    const repo = freshRepo()
    const proj = projects.addProject({ root: repo, name: 'trunk-stranded-reply' })

    // Task A: stranded in landing_queued after a completed run and a human reply (exact t1444 DB state)
    const tQueued = tasks.createTask({ title: 'Stranded queued', projectId: proj.id })
    tasks.markDelivered([tasks.messagesFor(tQueued.id)[0]!.id])
    const run = tasks.startRun({
      taskId: tQueued.id,
      projectId: proj.id,
      sessionId: null,
      workerId: 'w-test',
      quotaUnverified: false,
      costModelId: null
    })
    tasks.finishRun(run.id, 'completed', 'done')
    tasks.setStatus(tQueued.id, 'landing_queued', {
      assignee: null,
      holdReason: 'the trunk is not ready to receive this: the trunk has 1 uncommitted file(s) in it: src/pkg.egg-info/PKG-INFO.'
    })
    tasks.addMessage(tQueued.id, 'human', 'Can you fix the trunk issue?')

    // Task B: handed over to awaiting_human with an undelivered follow-up reply
    const tAwaiting = tasks.createTask({ title: 'Stranded awaiting', projectId: proj.id })
    tasks.markDelivered([tasks.messagesFor(tAwaiting.id)[0]!.id])
    tasks.addMessage(tAwaiting.id, 'system', 'Waiting on the trunk checkout: dirty', null, [], {
      event: 'landing.failed'
    })
    tasks.setStatus(tAwaiting.id, 'awaiting_human', {
      assignee: 'human',
      holdReason: 'the trunk is not ready to receive this: the trunk has 1 uncommitted file(s) in it: wip.txt.'
    })
    tasks.addMessage(tAwaiting.id, 'human', 'Please clean safe artifacts')

    // Keep repo dirty so synthetic queued task stays queued during retryQueuedLandings
    writeFileSync(join(repo, 'wip.txt'), 'dirty\n')

    // Synthetic un-run task in landing_queued must NOT be treated as a reply
    const tSynthetic = tasks.createTask({ title: 'Synthetic queued', projectId: proj.id })
    tasks.setStatus(tSynthetic.id, 'landing_queued')

    scheduler.reconcileTasks()
    expect(tasks.requireTask(tQueued.id).status).toBe('ready')
    expect(tasks.requireTask(tAwaiting.id).status).toBe('ready')
    expect(tasks.requireTask(tSynthetic.id).status).toBe('landing_queued')
    expect(attachments.grantedDirsFor(tQueued.id)).toContain(repo)
    expect(attachments.grantedDirsFor(tAwaiting.id)).toContain(repo)

    // Also verify retryQueuedLandings wakes an undelivered human follow-up immediately on tick
    tasks.setStatus(tQueued.id, 'landing_queued', {
      assignee: null,
      holdReason: 'the trunk is not ready to receive this: the trunk has 1 uncommitted file(s) in it: wip.txt.'
    })
    expect(await resolutions.retryQueuedLandings(1_000_000)).toBe(0)
    expect(tasks.requireTask(tQueued.id).status).toBe('ready')
  })

  it('resolveRetryOnTask prepares git trunk-blocker recovery with project.root access and refuses active leases', async () => {
    const repo = freshRepo()
    const proj = projects.addProject({ root: repo, name: 'trunk-resolve-git' })
    mkdirSync(join(repo, 'src', 'pkg.egg-info'), { recursive: true })
    writeFileSync(join(repo, 'src', 'pkg.egg-info', 'PKG-INFO'), 'Name: pkg\n')

    const task = tasks.createTask({ title: 'Resolve git trunk', projectId: proj.id })
    const branch = `warmstart/t${task.seq}-resolve-git`
    tasks.setTaskBranch(task.id, branch, 1)
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    const trunkIssue = await landing.trunkNotReady(repo, 'main', proj)
    expect(trunkIssue).toContain('uncommitted file(s) in it')
    expect(trunkIssue).toContain('src/')

    // Blocked behind another trunk task lease -> refuses
    const holder = tasks.createTask({ title: 'holder', projectId: proj.id, workspaceMode: 'trunk' })
    worktrees.claimTrunk(proj, holder.id)
    tasks.setStatus(task.id, 'awaiting_human', {
      assignee: 'human',
      holdReason: `the trunk is not ready to receive this: ${trunkIssue}`
    })
    const leasedRefusal = await resolutions.resolveRetryOnTask(task.id)
    expect(leasedRefusal.ok).toBe(false)
    expect(leasedRefusal.reason).toContain(`t${holder.seq} is working in the trunk`)

    // Release lease -> resolves into ready with writable project.root grant & safe guidance
    tasks.setStatus(holder.id, 'completed')
    const resolved = await resolutions.resolveRetryOnTask(task.id)
    expect(resolved).toEqual({ ok: true })
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(attachments.grantedDirsFor(task.id)).toContain(repo)

    const promptMsg = tasks.messagesFor(task.id).filter((m) => m.role === 'human').at(-1)?.text ?? ''
    expect(promptMsg).toContain(repo)
    expect(promptMsg).toContain('src/')
    expect(promptMsg).toContain(`git -C "${repo}" status`)
    expect(promptMsg).toContain('NEVER discard')
  })

  it('landTask preserves ready if a human replies while a retry landing is running', async () => {
    const repo = freshRepo()
    const proj = projects.addProject({ root: repo, name: 'trunk-reland-race' })
    const ws = join(dir, 'ws-reland-race')
    git(repo, 'worktree', 'add', '-b', 'warmstart/t-race', ws, 'main')
    writeFileSync(join(ws, 'work.txt'), 'committed\n')
    git(ws, 'add', 'work.txt')
    git(ws, 'commit', '-m', 'work')
    writeFileSync(join(repo, 'dirty.txt'), 'uncommitted\n')

    const task = tasks.createTask({ title: 'Race', projectId: proj.id })
    tasks.setTaskBranch(task.id, 'warmstart/t-race', 1)
    tasks.setStatus(task.id, 'landing_queued', {
      holdReason: 'the trunk is not ready to receive this: dirty.txt'
    })

    // Start landTask while landing_queued, then simulate continueTask firing mid-flight
    const pending = landing.landTask({
      project: proj,
      task: tasks.requireTask(task.id),
      workspacePath: ws,
      branch: 'warmstart/t-race',
      policy: 'commit-and-merge'
    })
    tasks.addMessage(task.id, 'human', 'Can you fix the trunk?')
    expect(scheduler.continueTask(task.id)).toBe('requeued')
    expect(tasks.requireTask(task.id).status).toBe('ready')

    const res = await pending
    expect(res.ok).toBe(false)
    expect(res.trunkBusy).toBe(true)
    expect(tasks.requireTask(task.id).status).toBe('ready')
  })

  const insertEndedSession = (id: string, projectId: string, workerId: string, cwd: string): void => {
    db.db()
      .prepare(
        `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at, closed_at, tokens_since_compact)
         values (?,?,?,?,?,?,?,?,?,?,?)`
      )
      .run(id, workerId, 'openai-compatible', 'stream', projectId, cwd, 'ended', 'work', Date.now(), Date.now(), 0)
  }

  it('completeTask auto-retries once on trunkNotReady and rests on awaiting_human on repeat', async () => {
    const repo = freshRepo()
    mkdirSync(join(repo, '.warmstart'), { recursive: true })
    writeFileSync(
      join(repo, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'trunk-auto-retry',
        workspaces: { poolSize: 1 },
        check: ['node -e "process.exit(0)"']
      })
    )
    git(repo, 'add', '.warmstart/project.json')
    git(repo, 'commit', '-m', 'configure check')
    const proj = projects.addProject({ root: repo, name: 'trunk-auto-retry' })
    const w = workers.createWorker({ label: 'AutoRetryW', adapterId: 'openai-compatible', enabled: false })
    await worktrees.ensurePool(proj)

    // 1. Dirty trunk triggers ONE automatic resolve-and-retry instead of sitting in landing_queued
    const task = tasks.createTask({ title: 'Auto trunk retry', projectId: proj.id, finishPolicy: 'commit-and-merge' })
    const branch = `warmstart/t${task.seq}-auto-trunk`
    tasks.setTaskBranch(task.id, branch, 1)
    const ws1 = await worktrees.claimWorkspace(proj, task.id)
    expect(ws1).not.toBeNull()
    await worktrees.prepareWorkspace(proj, ws1!, branch, tasks.requireTask(task.id))
    writeFileSync(join(ws1!.path, 'feature.txt'), 'done\n')
    git(ws1!.path, 'add', 'feature.txt')
    git(ws1!.path, 'commit', '-m', 'feature commit')

    // Dirty trunk with egg-info artifact
    mkdirSync(join(repo, 'src', 'app.egg-info'), { recursive: true })
    writeFileSync(join(repo, 'src', 'app.egg-info', 'PKG-INFO'), 'Name: app\n')

    const s1Id = '5e550000-0000-4000-8000-000000000101'
    insertEndedSession(s1Id, proj.id, w.id, ws1!.path)
    tasks.setStatus(task.id, 'running', { assignee: w.id })
    const r1 = tasks.startRun({ taskId: task.id, projectId: proj.id, sessionId: s1Id, workerId: w.id, quotaUnverified: false, costModelId: null })
    scheduler.workspaces.set(s1Id, { workspace: ws1!, projectId: proj.id })

    await scheduler.completeTask(s1Id, 'Implemented feature')
    const afterFirst = tasks.requireTask(task.id)
    expect(afterFirst.status, afterFirst.holdReason ?? '').toBe('ready')
    expect(afterFirst.resolveRetryAskedAt).not.toBeNull()
    expect(attachments.grantedDirsFor(task.id)).toContain(repo)
    expect(tasks.messagesFor(task.id).some((m) => /Retrying once automatically/.test(m.text))).toBe(true)

    // 2. If a second completion still hits dirty trunk, hand straight to awaiting_human (not stuck in landing_queued)
    const ws2 = await worktrees.claimWorkspace(proj, task.id)
    expect(ws2).not.toBeNull()
    await worktrees.prepareWorkspace(proj, ws2!, branch, tasks.requireTask(task.id))
    const s2Id = '5e550000-0000-4000-8000-000000000102'
    insertEndedSession(s2Id, proj.id, w.id, ws2!.path)
    tasks.setStatus(task.id, 'running', { assignee: w.id })
    tasks.startRun({ taskId: task.id, projectId: proj.id, sessionId: s2Id, workerId: w.id, quotaUnverified: false, costModelId: null })
    scheduler.workspaces.set(s2Id, { workspace: ws2!, projectId: proj.id })
    expect(r1.id).toBeTruthy()

    await scheduler.completeTask(s2Id, 'Still blocked')
    const afterSecond = tasks.requireTask(task.id)
    expect(afterSecond.status).toBe('awaiting_human')
    expect(afterSecond.assignee).toBe('human')
    expect(resolveRetryCauses(afterSecond)).toEqual(['trunkBlocked'])
  })

  it('completeTask keeps worktree landings queued behind an active trunk lease', async () => {
    const repo = freshRepo()
    mkdirSync(join(repo, '.warmstart'), { recursive: true })
    writeFileSync(
      join(repo, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'trunk-lease-queue',
        workspaces: { poolSize: 1 },
        check: ['node -e "process.exit(0)"']
      })
    )
    git(repo, 'add', '.warmstart/project.json')
    git(repo, 'commit', '-m', 'configure check')
    const proj = projects.addProject({ root: repo, name: 'trunk-lease-queue' })
    const w = workers.createWorker({ label: 'LeaseQueueW', adapterId: 'openai-compatible', enabled: false })
    await worktrees.ensurePool(proj)

    // Contrast with dirty-trunk retry: another Warmstart task holding the trunk lease waits quietly in landing_queued
    const holder = tasks.createTask({ title: 'Trunk holder', projectId: proj.id, workspaceMode: 'trunk' })
    worktrees.claimTrunk(proj, holder.id)
    const leaseTask = tasks.createTask({ title: 'Behind lease', projectId: proj.id, finishPolicy: 'commit-and-merge' })
    const leaseBranch = `warmstart/t${leaseTask.seq}-behind-lease`
    tasks.setTaskBranch(leaseTask.id, leaseBranch, 1)
    const ws3 = await worktrees.claimWorkspace(proj, leaseTask.id)
    expect(ws3).not.toBeNull()
    await worktrees.prepareWorkspace(proj, ws3!, leaseBranch, tasks.requireTask(leaseTask.id))
    writeFileSync(join(ws3!.path, 'lease.txt'), 'ok\n')
    git(ws3!.path, 'add', 'lease.txt')
    git(ws3!.path, 'commit', '-m', 'lease work')
    const s3Id = '5e550000-0000-4000-8000-000000000103'
    insertEndedSession(s3Id, proj.id, w.id, ws3!.path)
    tasks.setStatus(leaseTask.id, 'running', { assignee: w.id })
    tasks.startRun({ taskId: leaseTask.id, projectId: proj.id, sessionId: s3Id, workerId: w.id, quotaUnverified: false, costModelId: null })
    scheduler.workspaces.set(s3Id, { workspace: ws3!, projectId: proj.id })

    await scheduler.completeTask(s3Id, 'Done behind holder')
    const behindLease = tasks.requireTask(leaseTask.id)
    expect(behindLease.status).toBe('landing_queued')
    expect(behindLease.resolveRetryAskedAt).toBeNull()
    expect(isTrunkLeaseReason(behindLease.holdReason)).toBe(true)

    tasks.setStatus(holder.id, 'completed')
  })

  it('resolveRetryOnTask formats jj-specific trunk recovery instructions on colocated jj repos', async () => {
    let hasJj = false
    try {
      execFileSync('jj', ['--version'], { stdio: 'ignore' })
      hasJj = true
    } catch {
      // jj not installed on host
    }
    if (!hasJj) return

    const jjRepo = freshRepo()
    execFileSync('jj', ['git', 'init', '--colocate'], { cwd: jjRepo, stdio: 'ignore' })
    const jjProj = projects.addProject({ root: jjRepo, name: 'trunk-resolve-jj', vcs: 'jj' })
    mkdirSync(join(jjRepo, 'src', 'newsroom.egg-info'), { recursive: true })
    writeFileSync(join(jjRepo, 'src', 'newsroom.egg-info', 'PKG-INFO'), 'Name: newsroom\n')

    const task = tasks.createTask({ title: 'Resolve jj trunk', projectId: jjProj.id })
    tasks.setTaskBranch(task.id, `warmstart/t${task.seq}-jj-trunk`, 1)
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])
    const issue = await landing.trunkNotReady(jjRepo, 'main', jjProj)
    expect(issue).toContain('src/newsroom.egg-info/PKG-INFO')
    tasks.setStatus(task.id, 'landing_queued', {
      assignee: null,
      holdReason: `the trunk is not ready to receive this: ${issue}`
    })

    expect(await resolutions.resolveRetryOnTask(task.id)).toEqual({ ok: true })
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(attachments.grantedDirsFor(task.id)).toContain(jjRepo)
    const msg = tasks.messagesFor(task.id).filter((m) => m.role === 'human').at(-1)?.text ?? ''
    expect(msg).toContain(`jj -R "${jjRepo}" status`)
    expect(msg).toContain(`jj -R "${jjRepo}" new main`)
    expect(msg).toContain('src/newsroom.egg-info/PKG-INFO')
  })
})
