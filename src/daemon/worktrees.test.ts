import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { createWorktreesHarness, type WorktreesHarness } from './worktrees.test-helpers.js'

let h: WorktreesHarness
let projects: WorktreesHarness['projects']
let worktrees: WorktreesHarness['worktrees']
let resources: WorktreesHarness['resources']
let scheduler: WorktreesHarness['scheduler']
let text: WorktreesHarness['text']
let git: WorktreesHarness['git']
let makeProject: WorktreesHarness['makeProject']
let makeProjectWithRemote: WorktreesHarness['makeProjectWithRemote']
let _unusedSeq = 0

beforeAll(async () => {
  h = await createWorktreesHarness()
  ;({ projects, worktrees, resources, scheduler, text, git, makeProjectWithRemote } = h)
  makeProject = (poolSize = 1) => {
    _unusedSeq += 1
    return h.makeProject(poolSize)
  }
})

afterAll(() => {
  h.teardown()
})


describe('making a workspace pool smaller', () => {
  it('keeps every live workspace claim and its worktree until its run releases it', async () => {
    // ⛔ A smaller pool is a limit on the *next* dispatch, not permission to tear down work that is
    // already running. In particular ws2/ws3 may be carrying branches which no other worktree has
    // checked out, so removing either one to make the setting literal would lose the task's work.
    const project = makeProject(3)
    const first = await worktrees.claimWorkspace(project, 'run-1')
    const second = await worktrees.claimWorkspace(project, 'run-2')
    const third = await worktrees.claimWorkspace(project, 'run-3')

    expect([first?.path, second?.path, third?.path]).toHaveLength(3)
    expect(first?.path).not.toBe(second?.path)
    expect(second?.path).not.toBe(third?.path)

    const smaller = projects.setProjectPolicy(project.id, { poolSize: 1 })
    const members = await worktrees.ensurePool(smaller)
    const state = resources.availability(resources.workspacePoolId(project.id))

    expect(members).toEqual([first!.path])
    expect(state?.resource.capacity).toBe(1)
    // The two claims outside the newly selectable member list are still real until their runs end.
    expect(state?.claims.map((claim) => claim.id).sort()).toEqual(
      [first, second, third].map((workspace) => workspace!.claimId).sort()
    )
    expect(state?.inUse).toBe(3)
    expect(existsSync(second!.path)).toBe(true)
    expect(existsSync(third!.path)).toBe(true)

    // The lower cap only holds future dispatches; it never steals a running task's slot.
    expect(await worktrees.claimWorkspace(smaller, 'run-4')).toBeNull()

    worktrees.releaseWorkspace(first!.claimId)
    worktrees.releaseWorkspace(second!.claimId)
    expect(await worktrees.claimWorkspace(smaller, 'run-5')).toBeNull()

    worktrees.releaseWorkspace(third!.claimId)
    const next = await worktrees.claimWorkspace(smaller, 'run-6')
    expect(next?.path).toBe(first!.path)
    worktrees.releaseWorkspace(next!.claimId)
  })
})


describe('claiming a workspace somebody left dirty', () => {
  it('still puts the task on its own branch', async () => {
    const project = makeProject()
    const first = await worktrees.claimWorkspace(project, 'run-1')
    expect(first).not.toBeNull()

    // Exactly the state ws1 was in: a tracked file edited, and never committed.
    writeFileSync(join(first!.path, 'kept.txt'), 'what the last run was in the middle of\n')
    worktrees.releaseWorkspace(first!.claimId)

    // ⛔ And the base has moved since. This half is what makes the test reproduce: git only refuses
    // a switch that would *overwrite* the dirty file, so a workspace whose base still matches its
    // working tree switches happily with the dirt in tow. ws1 was a day behind origin/main and had
    // edited three of the files that had changed in between — that is the whole failure.
    writeFileSync(join(project.root, 'kept.txt'), 'and the trunk moved on since\n')
    git(project.root, 'commit', '-am', 'the base moves under a parked workspace')

    const second = await worktrees.claimWorkspace(project, 'run-2')
    const branch = worktrees.branchNameFor(4, 'refine the workers table')
    const result = await worktrees.prepareWorkspace(project, second!, branch)

    expect(result.error).toBeUndefined()
    expect(result.ok).toBe(true)
    expect(git(second!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    worktrees.releaseWorkspace(second!.claimId)
  })

  it('keeps the work it moved out of the way, rather than resetting over it', async () => {
    // ⛔ The point of the whole fix. A dirty slot usually means the last run *failed*, which is
    // exactly when its half-finished edits are worth the most — so they are recoverable, by name.
    const project = makeProject()
    const first = await worktrees.claimWorkspace(project, 'run-1')
    writeFileSync(join(first!.path, 'kept.txt'), 'the only copy of this sentence\n')
    writeFileSync(join(first!.path, 'brand-new.txt'), 'and an untracked file too\n')
    worktrees.releaseWorkspace(first!.claimId)

    const second = await worktrees.claimWorkspace(project, 'run-2')
    await worktrees.prepareWorkspace(project, second!, worktrees.branchNameFor(9, 'later task'))

    const stashes = git(second!.path, 'stash', 'list')
    expect(stashes).toMatch(/warmstart: 2 file\(s\)/)

    // The branch starts from the committed content, not from what was rescued...
    expect(text(join(second!.path, 'kept.txt'))).toBe('as committed\n')
    // ...and both files come back, the untracked one included.
    git(second!.path, 'stash', 'pop')
    expect(text(join(second!.path, 'kept.txt'))).toBe('the only copy of this sentence\n')
    expect(text(join(second!.path, 'brand-new.txt'))).toBe('and an untracked file too\n')
    worktrees.releaseWorkspace(second!.claimId)
  })

  it('stashes nothing when there was nothing to stash', async () => {
    // ⚠️ Otherwise every claim would leave a stash behind, and `git stash list` — the one place a
    // person goes to find rescued work — would fill with empty entries until it was useless.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(1, 'a clean start'))
    expect(git(ws!.path, 'stash', 'list')).toBe('')
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

/**
 * Work an interrupted run never committed.
 *
 * ⛔ Measured on t91 and t92, 2026-09-01. Both were preempted mid-run with everything they had done
 * still uncommitted. Parking stashed it — correctly, by the rules as they then stood — and left both
 * branches sitting at the base commit with no commits of their own. The next run checked the branch
 * out, saw nothing, and started again: t92 spent 13.3M tokens re-deriving work that was in
 * `stash@{0}` the whole time. A stash belongs to a *repository*; a branch is the only thing the next
 * run of a task is guaranteed to be handed.
 *
 * ⚠️ Real git, for the same reason as everything else in this file: the whole behaviour is what git
 * does with a dirty tree, a detached HEAD and a commit trailer.
 */

describe('workspace ACL hygiene', () => {
  it('cleanWorkspaceAcls runs without error on workspace and non-existent paths', async () => {
    await expect(worktrees.cleanWorkspaceAcls('non-existent-path')).resolves.toBeUndefined()
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, 'run-acl')
    await expect(worktrees.cleanWorkspaceAcls(ws!.path)).resolves.toBeUndefined()
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

/**
 * The `.git` pointer of a pool member, and the slot an agent broke by rewriting it.
 *
 * ⛔ Measured on t410, 2026-09-13. A Muse Code run bridged through WSL wrote
 * `gitdir: /mnt/c/Dev/warmstart/.git/worktrees/ws3` over ws3's pointer so its own file tools could
 * open the worktree. Windows git then answered *not a git repository* for ws3; the release could
 * not park it (`git switch --detach` failed), the branch stayed registered to ws3 in the common
 * `.git`, and the operator's **Reassign** died on
 * *'warmstart/t410-…' is already used by worktree at 'C:/Dev/warmstart_workspaces/ws3'*.
 *
 * ⚠️ Real git throughout: the defect is in what git does with a pointer it cannot follow, and the
 * fix is git's own `worktree repair`.
 */

describe('the back-pointer a pool member leaves in the trunk', () => {
  it('is relative on Windows, so a git on either side of WSL lists the pool as healthy', async () => {
    const project = makeProject(1)
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const gitDir = git(ws!.path, 'rev-parse', '--absolute-git-dir')
    const back = readFileSync(join(gitDir, 'gitdir'), 'utf8').trim()
    if (process.platform === 'win32') {
      expect(back).toMatch(/^\.\.\//)
      expect(readFileSync(join(project.root, '.git', 'config'), 'utf8')).toMatch(/relativeWorktrees = true/i)
    } else {
      // Elsewhere the pointer alone is rewritten, and the trunk's config is not touched.
      expect(readFileSync(join(project.root, '.git', 'config'), 'utf8')).not.toMatch(/relativeWorktrees/i)
    }
    expect(readFileSync(join(ws!.path, '.git'), 'utf8').trim()).toMatch(/^gitdir: \.\.\//)
    expect(git(project.root, 'worktree', 'list', '--porcelain')).not.toMatch(/prunable/)
    expect(() => git(ws!.path, 'status', '--porcelain')).not.toThrow()
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

describe('workspace pool dynamic resizing and stale lock cleanup', () => {
  it('removes stale index.lock and HEAD.lock from a worktree', async () => {
    const project = makeProject(1)
    const ws = await worktrees.claimWorkspace(project, 'run-lock-test')
    const gitDir = git(ws!.path, 'rev-parse', '--absolute-git-dir')
    const indexLock = join(gitDir, 'index.lock')
    const headLock = join(gitDir, 'HEAD.lock')
    writeFileSync(indexLock, '')
    writeFileSync(headLock, '')
    expect(existsSync(indexLock)).toBe(true)
    expect(existsSync(headLock)).toBe(true)

    worktrees.cleanStaleGitLocks(ws!.path)
    expect(existsSync(indexLock)).toBe(false)
    expect(existsSync(headLock)).toBe(false)

    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('serializes concurrent ensurePool invocations without error', async () => {
    const project = makeProject(1)
    const updated = projects.setProjectPolicy(project.id, { poolSize: 3 })
    const results = await Promise.all([
      worktrees.ensurePool(updated),
      worktrees.ensurePool(updated),
      worktrees.ensurePool(updated)
    ])
    expect(results[0]).toHaveLength(3)
    expect(results[1]).toEqual(results[0])
    expect(results[2]).toEqual(results[0])
  })

  it('gracefully parks idle extra workspaces when pool size is reduced, leaving occupied ones alone', async () => {
    const project = makeProject(2)
    const ws1 = await worktrees.claimWorkspace(project, 'run-1')
    const ws2 = await worktrees.claimWorkspace(project, 'run-2')
    git(ws2!.path, 'switch', '-c', 'warmstart/t999-held-work', 'main')

    // Reduce pool size to 1 while ws2 is claimed
    const smaller = projects.setProjectPolicy(project.id, { poolSize: 1 })
    await worktrees.ensurePool(smaller)

    // ws2 is occupied by an open claim, so ensurePool does not touch its branch
    expect(git(ws2!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('warmstart/t999-held-work')

    // Now release ws2 so it becomes idle
    worktrees.releaseWorkspace(ws2!.claimId)

    // ensurePool again now sees ws2 as idle and gracefully parks it
    await worktrees.ensurePool(smaller)
    expect(git(ws2!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')

    worktrees.releaseWorkspace(ws1!.claimId)
  })

  it('priorWorkspacePathFor prefers workspace currently on the task branch when no past sessions exist', async () => {
    const project = makeProject(2)
    const ws1 = await worktrees.claimWorkspace(project, 'holder-branch-1')
    const ws2 = await worktrees.claimWorkspace(project, 'holder-branch-2')

    // Switch ws2 to task's branch
    const branch = 'warmstart/t714-for-workspaces-should-we-use-more-app-sp'
    git(ws2!.path, 'switch', '-c', branch, 'main')

    const taskMock = {
      id: 'task-714',
      seq: 714,
      title: 'for workspaces should we use more app sp',
      branchUnit: 1,
      branch,
      constraints: {}
    } as never

    const preferred = await scheduler.priorWorkspacePathFor(taskMock, 'worker-1', project)
    expect(preferred).toBe(ws2!.path)

    worktrees.releaseWorkspace(ws1!.claimId)
    worktrees.releaseWorkspace(ws2!.claimId)
  })

  it('retains the same workspace slot and uncommitted changes across worker reassignments', async () => {
    const project = makeProject(2)
    const ws1 = await worktrees.claimWorkspace(project, 'task-reassign-ws')
    expect(ws1).not.toBeNull()

    // Task starts branch on ws1 and writes uncommitted local file
    const branch = 'warmstart/t911-reassign-slot'
    git(ws1!.path, 'switch', '-c', branch, 'main')
    writeFileSync(join(ws1!.path, 'stale-local-change.txt'), 'uncommitted content before reassignment\n')

    const taskMock = {
      id: 'task-reassign-ws',
      seq: 911,
      title: 'reassign slot',
      branchUnit: 1,
      branch,
      constraints: {}
    } as never

    // The claim is held by task.id
    const held = worktrees.workspaceHeldBy(project, 'task-reassign-ws')
    expect(held).not.toBeNull()
    expect(held?.path).toBe(ws1!.path)

    // Reassigned to worker B: preferPath is priorWorkspacePathFor
    const preferPath = await scheduler.priorWorkspacePathFor(taskMock, 'worker-b', project)
    expect(preferPath).toBe(ws1!.path)

    // A dispatch to worker B claims or re-uses the held workspace
    let wsNext = worktrees.workspaceHeldBy(project, 'task-reassign-ws')
    wsNext ??= await worktrees.claimWorkspace(project, 'task-reassign-ws', preferPath)

    // Crucially: it claimed ws1 (the exact same slot), NOT ws2!
    expect(wsNext!.path).toBe(ws1!.path)

    // Prepare workspace on the same slot:
    const prep = await worktrees.prepareWorkspace(project, wsNext!, branch, taskMock)
    expect(prep.ok).toBe(true)

    // Stale local change was not destroyed or lost
    expect(existsSync(join(wsNext!.path, 'stale-local-change.txt'))).toBe(true)

    worktrees.releaseWorkspace(wsNext!.claimId)
  })
})

/**
 * A branch whose content reached the trunk under different SHAs.
 *
 * ⛔ t948: Loose ends reported *not landed* for work that was merged — a panel of rows the
 * operator's own investigation always disagreed with. SHA reachability (`commitsOnlyOn`) cannot
 * see a squash merge (new commit), a cherry-pick or a rebase landing (new SHAs), nor work that
 * reached the origin without passing through this machine's refs (no fetch since the merge).
 *
 * ⚠️ Real git throughout, in temporary repositories. Every defect here is in what git reports
 * for a shape of history, so a stubbed git would pass against the broken version — which reads
 * every one of these branches as `contentLanded: false`.
 */
