import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { createLandingCornersHarness, type LandingCornersHarness } from './landingcorners.test-helpers.js'

let h: LandingCornersHarness
let projects: LandingCornersHarness['projects']
let tasks: LandingCornersHarness['tasks']
let cancel: LandingCornersHarness['cancel']
let git: LandingCornersHarness['git']
let seed: LandingCornersHarness['seed']
let rescueCommit: LandingCornersHarness['rescueCommit']
let land: LandingCornersHarness['land']
let said: LandingCornersHarness['said']

beforeAll(async () => {
  h = await createLandingCornersHarness()
  ;({ projects, tasks, cancel, git, seed, rescueCommit, land, said } = h)
})

afterEach(() => {
  h.archiveOpenProjects()
})

afterAll(() => {
  h.teardown()
})

/**
 * A run that was stopped, not finished.
 *
 * ⛔ Both shapes present as *a clean workspace on a branch with no commits*, which is byte-for-byte
 * what a question-only task leaves behind. The difference is only ever visible somewhere the verdict
 * was not looking.
 */
describe('a task whose run was preempted', () => {
  it('does not call a stashed afternoon "nothing to land"', async () => {
    // ⛔ t91/t92, 2026-09-01. `rescueDirt` stashes when HEAD is detached; the branch is then level
    // with the trunk and the tree is clean, and the finish said "the trunk was not touched — work
    // that answers a question rather than changing a file is finished here". It was not finished.
    const branch = 'warmstart/t91-preempted'
    const { project, taskId, root } = seed(branch)
    writeFileSync(join(root, 'afternoon.txt'), 'the only copy\n')
    git(root, 'stash', 'push', '--include-untracked', '-m', 'rescued')

    const result = await land(project, taskId, root, branch)
    expect(result.ok).toBe(false)
    expect(result.nothingToLand).toBeUndefined()
    expect(result.reason).toContain('stash')
    expect(tasks.requireTask(taskId).status).toBe('awaiting_human')
    expect(said(taskId)).toContain('git stash apply')
  })

  it('keeps the branch when the work is in a stash, so the name still leads back to it', async () => {
    const branch = 'warmstart/t93-keep-the-branch'
    const { project, taskId, root } = seed(branch)
    writeFileSync(join(root, 'work.txt'), 'unfinished\n')
    git(root, 'stash', 'push', '--include-untracked', '-m', 'rescued')

    await land(project, taskId, root, branch)
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('is not blocked by a stash somebody else left in the same repository', async () => {
    // ⛔ Stashes are repository-wide — every pool member reports the same list — so counting them
    // globally would let one unrelated leftover hold every future task in the project at
    // `awaiting_human`. Git's own `On <branch>:` prefix ties an entry to the run that made it.
    const branch = 'warmstart/t94-innocent'
    const { project, taskId, root } = seed(branch)
    git(root, 'switch', '-c', 'warmstart/t95-somebody-else')
    writeFileSync(join(root, 'theirs.txt'), 'not mine\n')
    git(root, 'stash', 'push', '--include-untracked', '-m', 'theirs')
    git(root, 'switch', branch)

    const result = await land(project, taskId, root, branch)
    expect(result.ok).toBe(false)
    expect(result.reason).toContain('the agent made no commits')
    expect(tasks.getTask(taskId)?.status).toBe('awaiting_human')
    // ⛔ And the reason is the empty-commit guard, NOT because of the other branch's stash
    expect(tasks.getTask(taskId)?.holdReason).toBe('the agent made no commits — Complete accepts that, or reply to continue')
  })

  it('refuses a tip that is only the rescue, however many times it was preempted', async () => {
    // ⚠️ Preemption can happen twice in one window. Two stacked rescues are still nothing finished,
    // and the tip check must not be fooled by there being real *history* below it.
    const branch = 'warmstart/t96-twice'
    const { project, taskId, root } = seed(branch)
    writeFileSync(join(root, 'first.txt'), 'attempt one\n')
    rescueCommit(root, 1)
    writeFileSync(join(root, 'second.txt'), 'attempt two\n')
    rescueCommit(root, 2)

    const result = await land(project, taskId, root, branch)
    expect(result.ok).toBe(false)
    expect(result.reason).toContain('rescued')
  })

  it('lands once the resumed run finishes something on top', async () => {
    const branch = 'warmstart/t97-resumed'
    const { project, taskId, root } = seed(branch)
    writeFileSync(join(root, 'half.txt'), 'as far as it got\n')
    rescueCommit(root, 1)
    writeFileSync(join(root, 'half.txt'), 'and then finished\n')
    git(root, 'commit', '-am', 'finish it')

    const result = await land(project, taskId, root, branch)
    expect(result.reason ?? '').not.toContain('rescued')
  })

  it('still refuses a workspace that is simply dirty, which is a different failure', async () => {
    // ⚠️ Uncommitted work in the tree is not a stash and not a rescue: the slot is still being held
    // and the message has to say where the files are, not offer `git stash apply`.
    const branch = 'warmstart/t98-dirty'
    const { project, taskId, root } = seed(branch)
    writeFileSync(join(root, 'live.txt'), 'still being edited\n')

    const result = await land(project, taskId, root, branch)
    expect(result.ok).toBe(false)
    expect(said(taskId)).toContain('uncommitted')
    expect(said(taskId)).not.toContain('git stash apply')
  })

  it('leaves a task that asked to be verified alone, stash or no stash', async () => {
    // ⛔ `verification: required` skips the whole shortcut. "Nothing landed" is still an outcome its
    // author wanted to see, and so is "it was stashed" — neither gets decided for them here.
    const branch = 'warmstart/t99-verify'
    const { project, taskId, root } = seed(branch)
    tasks.updateTask(taskId, { verification: 'required' })
    writeFileSync(join(root, 'work.txt'), 'unfinished\n')
    git(root, 'stash', 'push', '--include-untracked', '-m', 'rescued')

    const result = await land(project, taskId, root, branch)
    expect(result.ok).toBe(false)
    expect(result.reason).toContain('human verification')
  })
})

/**
 * The branch left behind, which nothing in the app could see.
 *
 * ⛔ Measured 2026-09-01: `t23` (finished 2026-08-29) and `t79` (cancelled 2026-08-31) were both
 * still in this repository, both carrying **zero** commits of their own. `retireBranch` swallows
 * every failure and returns `false`, nothing retried, and the loose-ends scan reads *workspaces* — so
 * a branch at rest, which is what every finished task leaves, was invisible to all of it.
 */
describe('the branch a cancelled task leaves', () => {
  const cancelWith = async (taskId: string, branch: string, resting: 'cancelled' | 'paused_user') => {
    tasks.setStatus(taskId, 'ready', { branch })
    await cancel.cancelTask(taskId, { restingState: resting, requestedBy: 'human' })
  }

  it('gives back the name when the task is cancelled outright and wrote nothing', async () => {
    const branch = 'warmstart/t79-asked-and-stopped'
    const { taskId, root } = seed(branch)
    git(root, 'switch', 'main')

    await cancelWith(taskId, branch, 'cancelled')
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('⛔ keeps a branch that has a commit on it, however the task ended', async () => {
    // ⛔ The promise at the top of `cancel.ts`. A cancelled task's work is still its work, and the
    // operator cancelled the run, not the commit.
    const branch = 'warmstart/t80-wrote-something'
    const { taskId, root } = seed(branch)
    writeFileSync(join(root, 'done.txt'), 'it got this far\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'partial work')
    git(root, 'switch', 'main')

    await cancelWith(taskId, branch, 'cancelled')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('keeps the branch of a task paused by a person, which is expected to resume into it', async () => {
    // ⛔ `paused_user` means *not like this, for now*. `resumeTask` documents keeping the branch, and
    // an empty one is the normal state of a task paused before its agent committed anything.
    const branch = 'warmstart/t81-paused-not-cancelled'
    const { taskId, root } = seed(branch)
    git(root, 'switch', 'main')

    await cancelWith(taskId, branch, 'paused_user')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('leaves a branch a worktree is still standing on, and says so rather than failing', async () => {
    // ⚠️ The common shape for a task cancelled *while running*: the workspace is parked when the
    // session exits, which has not happened yet. The cancel must not fail over it — the branch shows
    // up as a `stranded` loose end instead.
    const branch = 'warmstart/t82-still-checked-out'
    const { taskId, root } = seed(branch)

    await cancelWith(taskId, branch, 'cancelled')
    expect(tasks.requireTask(taskId).status).toBe('cancelled')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })
})

/**
 * The sweep that retires a finished task's empty branch without a click (t977).
 *
 * ⭐ t976 was a reclaim that found nothing to land; its empty branch then waited under Loose ends for
 * a **Retire it** whose licence the daemon already had. ⛔ The sweep deletes names only: every case
 * that could be work — a commit, a stash, a task that may resume — is pinned as kept.
 */
describe('the sweep that retires a finished task’s empty branch', () => {
  let sweep: typeof import('./branchsweep.js')
  beforeAll(async () => {
    sweep = await import('./branchsweep.js')
  })

  /** A task in `status` whose branch is named for it, the trunk back on `main`. */
  const finished = (status: 'completed' | 'cancelled' | 'paused_user' | 'failed') => {
    const seeded = seed('warmstart/naming')
    const branch = `warmstart/t${tasks.requireTask(seeded.taskId).seq}-sweep`
    git(seeded.root, 'branch', '-m', branch)
    git(seeded.root, 'switch', 'main')
    tasks.setStatus(seeded.taskId, status, { branch })
    return { ...seeded, branch }
  }

  it('retires the empty branch of a completed task and says so on its thread', async () => {
    const { taskId, root, branch } = finished('completed')
    expect((await sweep.retireSettledBranches()).retired).toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toBe('')
    expect(said(taskId)).toContain(`Deleted the empty branch \`${branch}\``)
  })

  it('steps an idle pool member off the branch to retire it', async () => {
    const { project, root, branch } = finished('completed')
    git(root, 'branch', '-D', branch)
    const poolRoot = projects.policyFor(project).workspaceRoot
    mkdirSync(poolRoot, { recursive: true })
    const member = join(poolRoot, 'ws1')
    git(root, 'worktree', 'add', '-b', branch, member, 'main')

    expect((await sweep.retireSettledBranches()).retired).toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toBe('')
    expect(git(member, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
  })

  it('retires a branch whose commit the trunk already holds under another SHA', async () => {
    const { root, branch } = finished('completed')
    git(root, 'switch', branch)
    writeFileSync(join(root, 'picked.txt'), 'landed by cherry-pick\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'picked')
    git(root, 'switch', 'main')
    git(root, 'cherry-pick', branch)

    expect((await sweep.retireSettledBranches()).retired).toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toBe('')
  })

  it('⛔ keeps a branch carrying a commit the trunk does not have', async () => {
    const { taskId, root, branch } = finished('completed')
    git(root, 'switch', branch)
    writeFileSync(join(root, 'work.txt'), 'real work\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'real work')
    git(root, 'switch', 'main')

    expect((await sweep.retireSettledBranches()).retired).not.toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
    expect(said(taskId)).not.toContain('Deleted the empty branch')
  })

  it('⛔ keeps an empty branch a stash was taken off', async () => {
    const { root, branch } = finished('completed')
    git(root, 'switch', branch)
    writeFileSync(join(root, 'stashed.txt'), 'moved out of the way\n')
    git(root, 'stash', 'push', '--include-untracked', '-m', 'rescued')
    git(root, 'switch', 'main')

    expect((await sweep.retireSettledBranches()).retired).not.toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('⛔ keeps the branch of a task that may still resume into it', async () => {
    const paused = finished('paused_user')
    const failed = finished('failed')

    const { retired } = await sweep.retireSettledBranches()
    expect(retired).not.toContain(paused.branch)
    expect(retired).not.toContain(failed.branch)
    expect(git(paused.root, 'branch', '--list', paused.branch)).toContain(paused.branch)
    expect(git(failed.root, 'branch', '--list', failed.branch)).toContain(failed.branch)
  })

  it('⛔ keeps a branch the project checkout itself is standing on', async () => {
    const { root, branch } = finished('completed')
    git(root, 'switch', branch)

    expect((await sweep.retireSettledBranches()).retired).not.toContain(branch)
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
    git(root, 'switch', 'main')
  })
})
