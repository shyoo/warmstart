import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { createWorktreesHarness, type WorktreesHarness } from './worktrees.test-helpers.js'

let h: WorktreesHarness
let dir: string
let worktrees: WorktreesHarness['worktrees']
let text: WorktreesHarness['text']
let git: WorktreesHarness['git']
let makeProject: WorktreesHarness['makeProject']
let seq = 0

beforeAll(async () => {
  h = await createWorktreesHarness()
  ;({ dir, worktrees, text, git } = h)
  makeProject = (poolSize = 1) => {
    seq += 1
    return h.makeProject(poolSize)
  }
})

afterAll(() => {
  h.teardown()
})


describe('an interrupted run that never committed', () => {
  it('puts the work on the branch, where the next run of the task will find it', async () => {
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const branch = worktrees.branchNameFor(91, 'dynamically adjust workspaces')
    await worktrees.prepareWorkspace(project, ws!, branch)

    // The state a preemption leaves: on the task's branch, edits made, nothing committed.
    writeFileSync(join(ws!.path, 'kept.txt'), 'the only copy of this sentence\n')
    writeFileSync(join(ws!.path, 'brand-new.txt'), 'and an untracked file too\n')

    const rescue = await worktrees.parkWorkspace(project, ws!.path)

    expect(rescue?.kind).toBe('commit')
    expect(rescue?.files).toBe(2)
    expect(rescue?.branch).toBe(branch)
    // ⛔ On the branch — not in a stash, which is what makes it travel.
    expect(git(ws!.path, 'stash', 'list')).toBe('')
    expect(git(ws!.path, 'show', `${branch}:brand-new.txt`)).toBe('and an untracked file too')
    expect(git(ws!.path, 'log', '--format=%s', '-1', branch)).toMatch(/^wip: 2 file\(s\)/)

    // And the next run gets it by doing nothing more than checking the branch out. ⚠️ The pool
    // here holds one member, so this is the same slot — which is the harder case, not the easier
    // one: it comes back detached at the base with none of the work in it.
    worktrees.releaseWorkspace(ws!.claimId)
    const next = await worktrees.claimWorkspace(project, 'run-2')
    await worktrees.prepareWorkspace(project, next!, branch)
    expect(text(join(next!.path, 'kept.txt'))).toBe('the only copy of this sentence\n')
    worktrees.releaseWorkspace(next!.claimId)
  })

  it('says at the tip that this is a rescue, so landing can refuse it', async () => {
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const branch = worktrees.branchNameFor(92, 'ai summarized titles')
    await worktrees.prepareWorkspace(project, ws!, branch)
    writeFileSync(join(ws!.path, 'kept.txt'), 'half an afternoon\n')
    await worktrees.parkWorkspace(project, ws!.path)

    git(ws!.path, 'switch', branch)
    expect(await worktrees.rescueAtTip(ws!.path)).toMatchObject({ files: 1 })

    // ⚠️ Only the tip. Work finished on top of a rescue is ordinary history, and the checks that run
    // at landing are what judge it.
    writeFileSync(join(ws!.path, 'kept.txt'), 'and then somebody finished it\n')
    git(ws!.path, 'commit', '-am', 'finish the job')
    expect(await worktrees.rescueAtTip(ws!.path)).toBeNull()
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('still stashes when HEAD is detached, because there is no branch to commit to', async () => {
    // ⚠️ A parked pool member is exactly this, and it is where the dirt in `prepareWorkspace` comes
    // from. Nothing to attach the work to, so the old behaviour is still the right one.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    expect(git(ws!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    writeFileSync(join(ws!.path, 'kept.txt'), 'left in a slot nobody owns\n')

    const rescue = await worktrees.parkWorkspace(project, ws!.path)
    expect(rescue?.kind).toBe('stash')
    expect(git(ws!.path, 'stash', 'list')).toMatch(/warmstart: 1 file\(s\)/)
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('sees through assume-unchanged, and stashes rather than commits what was behind it', async () => {
    // ⛔ t353/t355, 2026-09-11. Codex could not write the files, so it staged straight into the
    // index, committed, and marked the files assume-unchanged to quiet `git status`. Status was
    // empty, the rescue found nothing, and every later `switch` in ws1 refused with "local changes
    // would be overwritten" — and the working tree held the *old* content, so a `wip:` commit of it
    // would have reverted the agent's own work at the tip of its branch.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const branch = worktrees.branchNameFor(353, 'three ui fixes')
    await worktrees.prepareWorkspace(project, ws!, branch)

    const staged = join(dir, `staged${seq}.txt`)
    writeFileSync(staged, 'written into the index, never to disk\n')
    const blob = git(ws!.path, 'hash-object', '-w', staged)
    git(ws!.path, 'update-index', '--cacheinfo', `100644,${blob},kept.txt`)
    git(ws!.path, 'commit', '-m', 'staged straight into the index')
    git(ws!.path, 'update-index', '--assume-unchanged', 'kept.txt')
    // The state that fooled the rescue: a real commit, a lagging working tree, and a clean status.
    expect(text(join(ws!.path, 'kept.txt'))).toBe('as committed\n')
    expect(git(ws!.path, 'status', '--porcelain')).toBe('')

    const rescue = await worktrees.parkWorkspace(project, ws!.path)
    expect(rescue?.kind).toBe('stash')
    expect(git(ws!.path, 'stash', 'list')).toMatch(/1 of them hidden behind assume-unchanged/)
    // The park went through, the bit is gone, and the branch tip is still the agent's commit.
    expect(git(ws!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    expect(git(ws!.path, 'ls-files', '-v', 'kept.txt')).toBe('H kept.txt')
    expect(git(ws!.path, 'log', '--format=%s', '-1', branch)).toBe('staged straight into the index')

    // And the next claim of the slot gets the branch, with the committed content on disk.
    worktrees.releaseWorkspace(ws!.claimId)
    const next = await worktrees.claimWorkspace(project, 'run-2')
    const result = await worktrees.prepareWorkspace(project, next!, branch)
    expect(result.error).toBeUndefined()
    expect(text(join(next!.path, 'kept.txt'))).toBe('written into the index, never to disk\n')
    worktrees.releaseWorkspace(next!.claimId)
  })

  it('rescues nothing at all when the run committed everything it did', async () => {
    // ⚠️ Otherwise every park would leave a `wip:` commit, and `rescueAtTip` would block the landing
    // of every task that ever paused.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const branch = worktrees.branchNameFor(93, 'a tidy run')
    await worktrees.prepareWorkspace(project, ws!, branch)
    writeFileSync(join(ws!.path, 'kept.txt'), 'committed like a grown-up\n')
    git(ws!.path, 'commit', '-am', 'the work')

    expect(await worktrees.parkWorkspace(project, ws!.path)).toBeNull()
    expect(git(ws!.path, 'stash', 'list')).toBe('')
    expect(git(ws!.path, 'log', '--format=%s', '-1', branch)).toBe('the work')
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

/**
 * A run that stopped half-way through its own rebase.
 *
 * ⛔ t778, 2026-09-27. Muse committed, ran `git rebase main`, resolved the conflict in `HANDOFF.md`,
 * staged it, and its turn died on `rebase --continue`. The operator reassigned the task; the claim
 * stashed the five files and then `git switch` refused with *"cannot switch branch while rebasing"*,
 * so the task went to `failed` — as it would have on every retry.
 */
describe('a workspace left in the middle of a rebase', () => {
  /** t778's state, in the claimed slot: one commit on the branch, a conflicted rebase resolved and staged. */
  async function strandMidRebase(project: Project, holder: string, n: number) {
    const ws = await worktrees.claimWorkspace(project, holder)
    const branch = worktrees.branchNameFor(n, 'zoom the quality axis')
    await worktrees.prepareWorkspace(project, ws!, branch)
    writeFileSync(join(ws!.path, 'kept.txt'), 'the agent’s commit\n')
    git(ws!.path, 'commit', '-am', 'the agent’s work')
    const tip = git(ws!.path, 'rev-parse', 'HEAD')
    writeFileSync(join(project.root, 'kept.txt'), 'main moved underneath\n')
    git(project.root, 'commit', '-am', 'main moves')
    expect(() => git(ws!.path, 'rebase', 'main')).toThrow()
    writeFileSync(join(ws!.path, 'kept.txt'), 'the half-finished resolution\n')
    git(ws!.path, 'add', 'kept.txt')
    expect(git(ws!.path, 'status')).toMatch(/rebase in progress/)
    return { ws: ws!, branch, tip }
  }

  it('is unwound when the task is dispatched into the same slot again, and its commit is kept', async () => {
    const project = makeProject()
    const { ws, branch, tip } = await strandMidRebase(project, 'run-1', 778)
    worktrees.releaseWorkspace(ws.claimId)

    const next = await worktrees.claimWorkspace(project, 'run-2')
    const result = await worktrees.prepareWorkspace(project, next!, branch)

    expect(result.error).toBeUndefined()
    expect(result.ok).toBe(true)
    expect(git(next!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(git(next!.path, 'rev-parse', 'HEAD')).toBe(tip)
    // ⛔ The resolution went to a stash before the abort reset the tree — never discarded.
    expect(git(next!.path, 'stash', 'show', '-p', 'stash@{0}')).toContain('the half-finished resolution')
    worktrees.releaseWorkspace(next!.claimId)
  })

  it('is unwound in another slot that is still rebasing the branch the dispatch needs', async () => {
    // ⚠️ `worktree list` calls a slot mid-rebase `detached`, yet git refuses the branch everywhere else.
    const project = makeProject(2)
    const { ws, branch, tip } = await strandMidRebase(project, 'run-1', 779)
    const other = await worktrees.claimWorkspace(project, 'run-2')
    expect(other!.path).not.toBe(ws.path)

    const result = await worktrees.prepareWorkspace(project, other!, branch)

    expect(result.error).toBeUndefined()
    expect(git(other!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(git(other!.path, 'rev-parse', 'HEAD')).toBe(tip)
    expect(git(ws.path, 'status')).not.toMatch(/rebase in progress/)
    worktrees.releaseWorkspace(ws.claimId)
    worktrees.releaseWorkspace(other!.claimId)
  })

  it('is parked with its half-finished resolution stashed, not reset away', async () => {
    const project = makeProject()
    const { ws, branch, tip } = await strandMidRebase(project, 'run-1', 780)

    await worktrees.parkWorkspace(project, ws.path)

    expect(git(ws.path, 'status')).not.toMatch(/rebase in progress/)
    expect(git(ws.path, 'rev-parse', branch)).toBe(tip)
    expect(git(ws.path, 'stash', 'show', '-p', 'stash@{0}')).toContain('the half-finished resolution')
    worktrees.releaseWorkspace(ws.claimId)
  })
})

/**
 * Lending a resident conversation's worktree to another task.
 *
 * ⛔ Phase 2 of resident sessions. A session now keeps its worktree for as long as it lives, so the
 * next task to borrow the conversation needs the tree moved to *its* branch and put back afterwards.
 * The move is the dangerous half: the agent's context is full of file contents read from the branch
 * being left, and nothing about that context says they are stale.
 *
 * ⚠️ Real git again, for the same reason the tests above use it: every interesting case here is
 * something git does or refuses to do with a working tree, and a stub would agree with whatever the
 * implementation happened to believe.
 */
