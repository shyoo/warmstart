import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { createWorktreesHarness, type WorktreesHarness } from './worktrees.test-helpers.js'

let h: WorktreesHarness
let worktrees: WorktreesHarness['worktrees']
let text: WorktreesHarness['text']
let git: WorktreesHarness['git']
let makeProject: WorktreesHarness['makeProject']
let makeProjectWithRemote: WorktreesHarness['makeProjectWithRemote']
let _unusedSeq = 0

beforeAll(async () => {
  h = await createWorktreesHarness()
  ;({ worktrees, text, git, makeProjectWithRemote } = h)
  makeProject = (poolSize = 1) => {
    _unusedSeq += 1
    return h.makeProject(poolSize)
  }
})

afterAll(() => {
  h.teardown()
})


describe('moving a borrowed worktree to another branch', () => {
  it('switches a clean tree and reports where it came from', async () => {
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    const first = worktrees.branchNameFor(1, 'first task')
    await worktrees.prepareWorkspace(project, ws!, first)

    const second = worktrees.branchNameFor(2, 'second task')
    const moved = await worktrees.switchResidentBranch(project, ws!.path, second)

    expect(moved.error).toBeUndefined()
    expect(moved.ok).toBe(true)
    // ⛔ `from` is what the restore will be asked for later. Getting it wrong sends the borrowed
    // conversation back to the wrong branch, and the failure lands on a task that did nothing wrong.
    expect(moved.from).toBe(first)
    expect(git(ws!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(second)
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('goes back, because a restore is the same move in the other direction', async () => {
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    const mine = worktrees.branchNameFor(1, 'first task')
    await worktrees.prepareWorkspace(project, ws!, mine)
    writeFileSync(join(ws!.path, 'mine.txt'), 'work committed on my branch\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'my work')

    const borrower = worktrees.branchNameFor(2, 'second task')
    await worktrees.switchResidentBranch(project, ws!.path, borrower)
    const back = await worktrees.switchResidentBranch(project, ws!.path, mine)

    expect(back.ok).toBe(true)
    expect(back.from).toBe(borrower)
    expect(git(ws!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(mine)
    // ⭐ The whole promise made to the task that was parked: its branch is untouched.
    expect(text(join(ws!.path, 'mine.txt'))).toBe('work committed on my branch\n')
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('refuses a tree holding uncommitted work, and names the files', async () => {
    // ⛔ The rule, not a safety margin. Stashing to make room would take work that is currently
    // *visible* as a loose end and hide it in a stash the next reader has to know to look for -
    // which is the t5 failure with extra steps. A dirty tree keeps its task.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    const mine = worktrees.branchNameFor(1, 'first task')
    await worktrees.prepareWorkspace(project, ws!, mine)
    writeFileSync(join(ws!.path, 'kept.txt'), 'half-finished, not committed\n')

    const moved = await worktrees.switchResidentBranch(
      project,
      ws!.path,
      worktrees.branchNameFor(2, 'second task')
    )

    expect(moved.ok).toBe(false)
    expect(moved.error).toContain('kept.txt')
    // ⛔ And it really did not move. A refusal that had already switched would be worse than no
    // refusal at all.
    expect(git(ws!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(mine)
    expect(text(join(ws!.path, 'kept.txt'))).toBe('half-finished, not committed\n')
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('reports a modified file by its whole name, not missing its first letter', async () => {
    // ⛔ A real bug this suite found on the way past, and it had nothing to do with switching.
    // `--porcelain` writes a two-column status field, so a file modified but not staged begins the
    // line with a space (` M kept.txt`) — and `git()` trims its output, so `slice(3)` ate the first
    // character of every modified file's name. `kept.txt` was reported as `ept.txt`, everywhere
    // `workspaceState` is read: the loose-ends list, the refusal to land, and this refusal.
    //
    // ⚠️ Untracked files start with `??` and were never affected, which is exactly why it survived —
    // the loose-ends scan that found the t5 stash had no modified file in it to get wrong.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(1, 'first task'))
    writeFileSync(join(ws!.path, 'kept.txt'), 'edited, not staged\n')

    const state = await worktrees.workspaceState(ws!.path, 'main')
    expect(state.dirtyFiles).toEqual(['kept.txt'])
    expect(state.untrackedFiles).toEqual([])
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('refuses for a file git has never seen, not only for an edited one', async () => {
    // ⚠️ The half that `git status` reports differently and that `git add -u` would have dropped.
    // A new file is the most likely thing an agent leaves behind and the easiest to lose.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(1, 'first task'))
    writeFileSync(join(ws!.path, 'brand-new.txt'), 'never added\n')

    const moved = await worktrees.switchResidentBranch(
      project,
      ws!.path,
      worktrees.branchNameFor(2, 'second task')
    )
    expect(moved.ok).toBe(false)
    expect(moved.error).toContain('brand-new.txt')
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('does nothing at all when the tree is already on that branch', async () => {
    // ⚠️ Including when it is dirty. This is the common case - a task continuing its own work -
    // and refusing it because the agent has uncommitted edits would break every continuation.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    const mine = worktrees.branchNameFor(1, 'first task')
    await worktrees.prepareWorkspace(project, ws!, mine)
    writeFileSync(join(ws!.path, 'kept.txt'), 'still working on it\n')

    const moved = await worktrees.switchResidentBranch(project, ws!.path, mine)
    expect(moved.ok).toBe(true)
    expect(moved.from).toBe(mine)
    expect(text(join(ws!.path, 'kept.txt'))).toBe('still working on it\n')
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

// ------------------------------------------------------------- reading the trunk itself

/**
 * The two readings the trunk tripwire compares.
 *
 * ⛔ Taken in the **trunk**, which is the whole point: the failure being watched for is work landing
 * somewhere no agent was given, and a pooled worktree cannot observe its own absence.
 *
 * ⚠️ Every failure here must be `null` rather than a throw or a guess. A finish path that raised
 * because a branch did not resolve would turn a diagnostic into an outage, and one that returned a
 * stale or invented sha would fire the tripwire on innocent runs until somebody switched it off.
 */

describe('resuming a task whose branch was retired', () => {
  /** The state a finished, agent-pushed task leaves: work on `origin/main`, local `main` behind. */
  async function afterAnAgentPushedItsOwnWork(
    seqNo: number
  ): Promise<{ project: Project; path: string; branch: string; landed: string }> {
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, `session-${seqNo}`)
    const branch = worktrees.branchNameFor(seqNo, 'push my own work')
    await worktrees.prepareWorkspace(project, ws!, branch)

    writeFileSync(join(ws!.path, 'shipped.txt'), 'landed by the agent\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'the agent landed this itself')
    git(ws!.path, 'push', 'origin', 'HEAD:main')
    const landed = git(ws!.path, 'rev-parse', 'HEAD')

    // What the finish now does: detach where it stands, drop the ref.
    git(ws!.path, 'switch', '--detach', landed)
    git(ws!.path, 'branch', '-D', branch)

    return { project, path: ws!.path, branch, landed }
  }

  it('gives a cold dispatch its branch back, under the same name', async () => {
    // ⛔ The same name, not a new one. The branch *is* the task's name — every log line, every loose
    //    end and `taskOnBranch` all read it — so a resumed task that came back as `-2` would be a
    //    different task to everything that looks.
    const { project, path, branch } = await afterAnAgentPushedItsOwnWork(50)

    const prepared = await worktrees.prepareWorkspace(
      project,
      { index: 1, path, claimId: 'resume' },
      branch
    )

    expect(prepared.ok).toBe(true)
    expect(git(path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
  })

  it('cuts it from where the work landed, not from the trunk that is behind', async () => {
    // ⭐ The point of the whole exercise. The operator's `main` is two commits short of `origin/main`
    //    at this moment; a branch re-cut from it would silently drop the work the task just finished
    //    and hand the agent a checkout with its own change missing.
    const { project, path, branch, landed } = await afterAnAgentPushedItsOwnWork(51)
    expect(git(path, 'rev-parse', 'main')).not.toBe(landed)

    await worktrees.prepareWorkspace(project, { index: 1, path, claimId: 'resume' }, branch)

    expect(git(path, 'rev-parse', branch)).toBe(landed)
    expect(git(path, 'rev-parse', 'origin/main')).toBe(landed)
  })

  it('leaves the landed work in the checkout, which is what an agent will look at', async () => {
    // ⚠️ Asserted on the file rather than on a sha, because "the ref points at the right commit" and
    //    "the agent can see its own work" are different claims and only the second one matters here.
    const { project, path, branch } = await afterAnAgentPushedItsOwnWork(52)

    await worktrees.prepareWorkspace(project, { index: 1, path, claimId: 'resume' }, branch)

    expect(text(join(path, 'shipped.txt'))).toBe('landed by the agent\n')
  })

  it('gives a warm session its branch back too', async () => {
    // ⛔ The warm path is a separate function with its own copy of the switch-or-create, so it needs
    //    its own proof. A task continued into a live conversation takes this one and never touches
    //    `prepareWorkspace`.
    const { project, path, branch, landed } = await afterAnAgentPushedItsOwnWork(53)

    const moved = await worktrees.switchResidentBranch(project, path, branch)

    expect(moved.ok).toBe(true)
    expect(git(path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(git(path, 'rev-parse', branch)).toBe(landed)
  })

  it('re-creates nothing when the branch is still there, and keeps its commits', async () => {
    // ⛔ The guard. "Create it if it is missing" must not become "recreate it", or a task resumed
    //    with unlanded work on its branch would come back to an empty one and the commits would
    //    survive only in the reflog.
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, 'session-54')
    const branch = worktrees.branchNameFor(54, 'still here')
    await worktrees.prepareWorkspace(project, ws!, branch)
    writeFileSync(join(ws!.path, 'unlanded.txt'), 'never pushed anywhere\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'work that has not landed')
    const tip = git(ws!.path, 'rev-parse', 'HEAD')

    await worktrees.prepareWorkspace(project, ws!, branch)

    expect(git(ws!.path, 'rev-parse', branch)).toBe(tip)
    expect(git(ws!.path, 'rev-list', '--count', `origin/main..${branch}`)).toBe('1')
  })
})


