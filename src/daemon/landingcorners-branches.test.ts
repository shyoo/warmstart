import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { createLandingCornersHarness, type LandingCornersHarness } from './landingcorners.test-helpers.js'

let h: LandingCornersHarness
let dir: string
let db: LandingCornersHarness['db']
let projects: LandingCornersHarness['projects']
let tasks: LandingCornersHarness['tasks']
let worktrees: LandingCornersHarness['worktrees']
let finish: LandingCornersHarness['finish']
let git: LandingCornersHarness['git']
let seed: LandingCornersHarness['seed']
let said: LandingCornersHarness['said']

beforeAll(async () => {
  h = await createLandingCornersHarness()
  ;({ dir, db, projects, tasks, worktrees, finish, git, seed, said } = h)
})

afterEach(() => {
  h.archiveOpenProjects()
})

afterAll(() => {
  h.teardown()
})

describe('task branches the repository still has a name for', () => {
  it('reports a branch whose every commit is already in the trunk', async () => {
    const branch = 'warmstart/t23-stranded'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')

    const found = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(found).toMatchObject({ ahead: 0, heldBy: null, taskSeq: 23 })
  })

  it('counts what a branch is carrying, so real work is never mistaken for a leftover', async () => {
    const branch = 'warmstart/t24-has-work'
    const { project, root } = seed(branch)
    writeFileSync(join(root, 'real.txt'), 'a real change\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'a real change')
    git(root, 'switch', 'main')

    const found = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(found?.ahead).toBe(1)
  })

  /**
   * ⭐ t393–t395, 2026-09-12: three debate seats, each sitting exactly on local `main`, each listed
   * under Loose ends as carrying 15 commits — because local `main` was 15 ahead of `origin/main` and
   * the scan counted against the remote alone. What deleting the branch would lose is what counts.
   */
  it('does not count a trunk ahead of its remote as the branch’s own work', async () => {
    const branch = 'warmstart/t393-seat'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')
    git(root, 'update-ref', 'refs/remotes/origin/main', 'main')
    writeFileSync(join(root, 'unpushed.txt'), 'the operator has not pushed this\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'unpushed trunk work')
    git(root, 'branch', '-f', branch, 'main')

    const found = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(found?.ahead).toBe(0)
    // ⛔ Watched the other way: the remote-only count is exactly the false reading the panel showed.
    expect(git(root, 'rev-list', '--count', `origin/main..${branch}`)).toBe('1')

    git(root, 'switch', branch)
    writeFileSync(join(root, 'seat.txt'), 'a commit the seat really made\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'seat commit')
    git(root, 'switch', 'main')
    expect(await worktrees.commitsOnlyOn(root, branch, 'main')).toBe(1)
  })

  it('names the worktree holding a branch, which is why deleting it would fail', async () => {
    // ⚠️ The trunk is itself a worktree, and it is standing on this branch right now.
    const branch = 'warmstart/t25-held'
    const { project } = seed(branch)

    const found = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(found?.heldBy).not.toBeNull()
  })

  it('retires a branch that carries nothing', async () => {
    const branch = 'warmstart/t26-retire-me'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')

    expect(await worktrees.retireStrandedBranch(project, branch, 'main')).toEqual({ deleted: true })
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('⛔ refuses a branch that gained a commit since the panel was scanned', async () => {
    // ⛔ The whole reason `retireStrandedBranch` re-derives its own licence. The operator's click
    // arrives minutes after the scan; between the two an agent can push to that branch or a resumed
    // run can commit on it, and deleting it on the strength of a stale row destroys that commit.
    const branch = 'warmstart/t27-moved-under-us'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')
    const before = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(before?.ahead).toBe(0)

    git(root, 'switch', branch)
    writeFileSync(join(root, 'late.txt'), 'arrived after the scan\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'a late commit')
    git(root, 'switch', 'main')

    const verdict = await worktrees.retireStrandedBranch(project, branch, 'main')
    expect(verdict.deleted).toBe(false)
    expect(verdict.reason).toContain('1 commit')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('refuses a branch a worktree is standing on, and says which one', async () => {
    const branch = 'warmstart/t28-checked-out'
    const { project, root } = seed(branch)

    const verdict = await worktrees.retireStrandedBranch(project, branch, 'main')
    expect(verdict.deleted).toBe(false)
    expect(verdict.reason).toContain('active in')
    expect(verdict.reason).toContain('Switch that checkout to another branch')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  /**
   * ⭐ The trunk above refuses outright — that worktree is the operator's own. A branch sitting in
   * an idle, unclaimed pool member instead is exactly what `parkWorkspace` would have detached anyway
   * (t443, 2026-09-14: a finished task's branch, carrying nothing, sat checked out in an unclaimed
   * pool member and `retireStrandedBranch` refused it as if it were somebody working).
   */
  it('steps off an idle pool member to retire a branch checked out there', async () => {
    const branch = 'warmstart/t35-idle-pool-member'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')
    git(root, 'branch', '-D', branch)

    const poolRoot = projects.policyFor(project).workspaceRoot
    mkdirSync(poolRoot, { recursive: true })
    const member = join(poolRoot, 'ws1')
    git(root, 'worktree', 'add', '-b', branch, member, 'main')

    const held = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(held?.heldBy).not.toBeNull()

    expect(await worktrees.retireStrandedBranch(project, branch, 'main')).toEqual({ deleted: true })
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('says so plainly when asked about a branch that is not there', async () => {
    const { project } = seed('warmstart/t29-present')
    const verdict = await worktrees.retireStrandedBranch(
      project,
      'warmstart/t30-never-existed',
      'main'
    )
    expect(verdict.deleted).toBe(false)
    expect(verdict.reason).toContain('no branch')
  })

  /**
   * ⭐ **Delete it** — the explicit, operator-confirmed counterpart to `retireStrandedBranch`. It is
   * reached only from a click that already knows the branch carries real work and wants it gone
   * anyway, so unlike `retireStrandedBranch` it does not require `ahead === 0`.
   */
  it('deletes a branch that carries real commits, when the operator says to', async () => {
    const branch = 'warmstart/t31-not-needed'
    const { project, root } = seed(branch)
    git(root, 'switch', branch)
    writeFileSync(join(root, 'abandoned.txt'), 'work nobody wants anymore\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'abandoned work')
    git(root, 'switch', 'main')

    expect(await worktrees.deleteUnlandedBranch(project, branch, 'main')).toEqual({ deleted: true })
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('still refuses to delete a branch a worktree is standing on', async () => {
    const branch = 'warmstart/t32-checked-out'
    const { project, root } = seed(branch)

    const verdict = await worktrees.deleteUnlandedBranch(project, branch, 'main')
    expect(verdict.deleted).toBe(false)
    expect(verdict.reason).toContain('active in')
    expect(verdict.reason).toContain('Switch that checkout to another branch')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('steps off an idle pool member to delete a branch checked out there', async () => {
    const branch = 'warmstart/t36-idle-pool-member-delete'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')
    git(root, 'branch', '-D', branch)

    const poolRoot = projects.policyFor(project).workspaceRoot
    mkdirSync(poolRoot, { recursive: true })
    const member = join(poolRoot, 'ws1')
    git(root, 'worktree', 'add', '-b', branch, member, 'main')
    writeFileSync(join(member, 'abandoned.txt'), 'work nobody wants anymore\n')
    git(member, 'add', '-A')
    git(member, 'commit', '-m', 'abandoned work')

    expect(await worktrees.deleteUnlandedBranch(project, branch, 'main')).toEqual({ deleted: true })
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('says so plainly when asked to delete a branch that is not there', async () => {
    const { project } = seed('warmstart/t33-present')
    const verdict = await worktrees.deleteUnlandedBranch(
      project,
      'warmstart/t34-never-existed',
      'main'
    )
    expect(verdict.deleted).toBe(false)
    expect(verdict.reason).toContain('no branch')
  })

  it('reports a branch whose name no longer parses to a task, rather than hiding it', async () => {
    // ⚠️ `taskSeq: null` is not a reason to hide it. A branch nobody can trace back to a task is
    // *more* interesting than one that can be traced, not less.
    const branch = 'warmstart/hand-made-branch'
    const { project, root } = seed(branch)
    git(root, 'switch', 'main')

    const found = (await worktrees.taskBranches(project, 'main')).find((b) => b.branch === branch)
    expect(found).toMatchObject({ taskSeq: null, ahead: 0 })
  })

  // ⚠️ A minute, and it needs it. `scanLooseEnds` is deliberately whole-fleet: it builds the pool of
  // **every** project it can see and stats every member, so in this file it walks all of the
  // repositories seeded above. Under the default 5s it passed alone and timed out in the full run,
  // which is the worst shape a test can have — so the budget is stated rather than discovered.
  it(
    'surfaces it in the loose-ends scan, which is where an operator would ever see it',
    async () => {
      const { project, taskId, root } = seed('warmstart/temporary-panel-branch')
      const task = tasks.requireTask(taskId)
      const branch = `warmstart/t${task.seq}-in-the-panel`
      git(root, 'branch', '-m', branch)
      tasks.setStatus(task.id, 'completed')
      git(root, 'switch', 'main')

      const ends = (await finish.scanLooseEnds()).filter((e) => e.projectId === project.id)
      const stranded = ends.find((e) => e.branch === branch)
      expect(stranded?.kind).toBe('stranded')
      expect(stranded?.taskSeq).toBe(task.seq)
      expect(stranded?.summary).toContain('only the name is left')
    },
    60_000
  )

  it(
    'does not offer cleanup actions for a branch its active task still owns',
    async () => {
      const { project, taskId, root } = seed('warmstart/temporary-active-branch')
      const task = tasks.requireTask(taskId)
      const branch = `warmstart/t${task.seq}-still-working`
      git(root, 'branch', '-m', branch)

      const ends = (await finish.scanLooseEnds()).filter((e) => e.projectId === project.id)
      expect(ends.find((end) => end.branch === branch)).toBeUndefined()
      // It remains a normal ready task, not a hidden terminal state invented to clean up its branch.
      expect(tasks.requireTask(task.id).status).toBe('ready')
    },
    60_000
  )

  it(
    'lists a finished piece only once its open parent closes, and then folds the chain into one row',
    async () => {
      // ⛔ muturn, 2026-10-10 (t1041): an open conversation's finished pieces read as *not landed*
      // although it had merged most of them. Wired end to end here; the verdicts are in carried.test.ts.
      const { project, taskId, root } = seed('warmstart/temporary-parent-branch')
      const parent = tasks.requireTask(taskId)
      const parentBranch = `warmstart/t${parent.seq}.3-the-conversation`
      git(root, 'branch', '-m', parentBranch)
      const piece = (label: string) =>
        tasks.createTask({ title: label, projectId: project.id, createdBy: { kind: 'human' }, parentTaskId: parent.id })
      const first = piece('first piece')
      const second = piece('second piece')
      const firstBranch = `warmstart/t${first.seq}-first-piece`
      const secondBranch = `warmstart/t${second.seq}-second-piece`
      git(root, 'switch', '-c', firstBranch, 'main')
      writeFileSync(join(root, 'first.txt'), 'first\n')
      git(root, 'add', '-A')
      git(root, 'commit', '-m', 'first piece')
      git(root, 'switch', '-c', secondBranch)
      writeFileSync(join(root, 'second.txt'), 'second\n')
      git(root, 'add', '-A')
      git(root, 'commit', '-m', 'second piece')
      git(root, 'switch', parentBranch)
      git(root, 'merge', '--no-ff', '-m', 'take the first piece', firstBranch)
      git(root, 'switch', 'main')
      tasks.setStatus(first.id, 'completed')
      tasks.setStatus(second.id, 'completed')

      const open = (await finish.scanLooseEnds()).filter((e) => e.projectId === project.id)
      expect(open.filter((e) => e.kind === 'unlanded')).toEqual([])

      tasks.setStatus(parent.id, 'completed')
      const closed = (await finish.scanLooseEnds()).filter((e) => e.projectId === project.id && e.kind === 'unlanded')
      // The second piece holds the first; the parent holds the first too. Two rows, never three.
      expect(closed.map((e) => e.branch).sort()).toEqual([parentBranch, secondBranch].sort())
      const row = closed.find((e) => e.branch === secondBranch)
      expect(row?.count).toBe(2)
      expect(row?.summary).toContain(`also carries t${first.seq}`)
    },
    60_000
  )
})

/**
 * A pull request merged on GitHub, and the local branch it leaves behind.
 *
 * ⛔ t389, 2026-09-12: the PR was squash-merged, so both of its commits stay "ahead" of the trunk
 * forever and Loose ends offered **Land it**. The sweep already knew the PR had merged, but the
 * operator's own trunk had the branch checked out, so `retireMergedBranch` refused — with no trace,
 * every five minutes. What is pinned here: the row says *merged*, a refusal names the checkout once,
 * **Clean up** succeeds the moment the checkout moves, and a commit added after the merge is kept.
 *
 * ⚠️ A real bare `origin`, because the reconcile fetches it and checks the merge commit is on it.
 * GitHub itself is not reached: `refresh: false` settles on the recorded merge.
 */
describe('a branch whose pull request was squash-merged', () => {
  let deliveries: typeof import('./deliveries.js')
  beforeAll(async () => {
    deliveries = await import('./deliveries.js')
  })

  const squashMerged = (label: string) => {
    const { project, taskId, root } = seed('warmstart/temporary-pr-branch')
    const task = tasks.requireTask(taskId)
    const branch = `warmstart/t${task.seq}-${label}`
    git(root, 'branch', '-m', branch)
    const origin = join(dir, `origin-${label}.git`)
    git(dir, 'init', '--bare', origin)
    git(root, 'remote', 'add', 'origin', origin)
    git(root, 'push', 'origin', 'main')
    writeFileSync(join(root, 'feature.txt'), 'the change\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'the change')
    writeFileSync(join(root, 'feature.txt'), 'the change, reviewed\n')
    git(root, 'commit', '-am', 'review fixes')
    const head = git(root, 'rev-parse', 'HEAD')
    // What GitHub's "Squash and merge" leaves: one new commit on main, neither branch commit reachable.
    git(root, 'switch', 'main')
    git(root, 'merge', '--squash', branch)
    git(root, 'commit', '-m', `t${task.seq} (#139)`)
    const mergeSha = git(root, 'rev-parse', 'HEAD')
    git(root, 'push', 'origin', 'main')
    tasks.setStatus(task.id, 'completed')
    const url = `https://github.com/example/${label}/pull/139`
    const delivery = deliveries.recordPullRequestDelivery({
      taskId, projectId: project.id, url, target: 'main', branch, headSha: head
    })
    db.db().prepare("update task_deliveries set state = 'merged', merge_sha = ? where id = ?").run(mergeSha, delivery.id)
    return { project, taskId, root, branch, url }
  }

  const rowFor = async (projectId: string, branch: string) =>
    (await finish.scanLooseEnds()).find((e) => e.projectId === projectId && e.branch === branch)

  it(
    'is listed as merged, refuses once while the trunk holds it, and cleans up once it does not',
    async () => {
      const { project, taskId, root, branch, url } = squashMerged('held-by-trunk')
      git(root, 'switch', branch)

      const row = await rowFor(project.id, branch)
      expect(row?.kind).toBe('merged')
      expect(row?.summary).toContain(url)
      // ⛔ Watched red the other way: the ancestry count alone still calls this unlanded work.
      expect(await worktrees.commitsOnlyOn(root, branch, 'main')).toBe(2)

      const refused = await deliveries.cleanUpMergedBranch(project.id, branch, { refresh: false })
      expect(refused.deleted).toBe(false)
      expect(refused.reason).toContain('checked out')
      expect(refused.reason).toContain('`git switch main`')
      expect(git(root, 'branch', '--list', branch)).toContain(branch)
      // ⛔ Said on the thread once, not once per sweep.
      await deliveries.cleanUpMergedBranch(project.id, branch, { refresh: false })
      expect(said(taskId).match(/local branch kept/g)?.length).toBe(1)
      expect((await rowFor(project.id, branch))?.summary).toContain('Kept because')

      git(root, 'switch', 'main')
      expect(await deliveries.cleanUpMergedBranch(project.id, branch, { refresh: false })).toEqual({ deleted: true })
      expect(git(root, 'branch', '--list', branch)).toBe('')
      expect(said(taskId)).toContain('Pull request merged as')
      expect(await rowFor(project.id, branch)).toBeUndefined()
    },
    90_000
  )

  it(
    'keeps a branch that gained a commit after the merge, which is work the PR never had',
    async () => {
      const { project, root, branch } = squashMerged('moved-on')
      git(root, 'switch', branch)
      writeFileSync(join(root, 'later.txt'), 'after the merge\n')
      git(root, 'add', '-A')
      git(root, 'commit', '-m', 'after the merge')
      git(root, 'switch', 'main')

      const verdict = await deliveries.cleanUpMergedBranch(project.id, branch, { refresh: false })
      expect(verdict.deleted).toBe(false)
      expect(verdict.reason).toContain('has moved on')
      expect((await rowFor(project.id, branch))?.kind).toBe('unlanded')
    },
    90_000
  )

  it('steps an idle workspace off the branch rather than refusing it', async () => {
    const { project, root, branch } = squashMerged('idle-pool-member')
    const member = join(projects.policyFor(project).workspaceRoot, 'ws7')
    git(root, 'worktree', 'add', member, branch)

    expect(await deliveries.cleanUpMergedBranch(project.id, branch, { refresh: false })).toEqual({ deleted: true })
    expect(git(member, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })
})

/**
 * Cancelling is not finishing, and until 2026-09-01 that meant it tidied nothing at all.
 *
 * ⛔ Branch retirement lives only on the **finish** path — `landTask`, and `decideFinish`'s
 * nothing-to-land verdict. A cancel goes nowhere near either, so the branch created at dispatch was
 * orphaned by design. t79 was cancelled on 2026-08-31 after asking two questions and writing nothing;
 * its branch was still sitting at the base commit a day later, invisible to everything.
 *
 * ⚠️ The rule at the top of `cancel.ts` still holds: cancel destroys nothing. What is given back here
 * is a *name* on a branch carrying no commit the trunk does not already have.
 */
