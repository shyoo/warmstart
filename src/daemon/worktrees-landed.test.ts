import { execFileSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { createWorktreesHarness, type WorktreesHarness } from './worktrees.test-helpers.js'

let h: WorktreesHarness
let dir: string
let worktrees: WorktreesHarness['worktrees']
let git: WorktreesHarness['git']
let makeProject: WorktreesHarness['makeProject']
let makeProjectWithRemote: WorktreesHarness['makeProjectWithRemote']
let _unusedSeq = 0

beforeAll(async () => {
  h = await createWorktreesHarness()
  ;({ dir, worktrees, git, makeProjectWithRemote } = h)
  makeProject = (poolSize = 1) => {
    _unusedSeq += 1
    return h.makeProject(poolSize)
  }
})

afterAll(() => {
  h.teardown()
})


describe('reading where the trunk stands', () => {
  it('returns the target branch head', async () => {
    const project = makeProject()
    const sha = await worktrees.trunkTargetSha(project, 'main')
    expect(sha).toMatch(/^[0-9a-f]{40}$/)
  })

  it('says nothing for a branch that does not exist', async () => {
    // ⚠️ A project whose landing target has not been created yet is a real state, and it is not
    // evidence of anything. Null, so the comparison declines.
    const project = makeProject()
    expect(await worktrees.trunkTargetSha(project, 'no-such-branch')).toBeNull()
  })

  it('says nothing for a project that is not under git', async () => {
    const project = { ...makeProject(), vcs: 'none' } as Project
    expect(await worktrees.trunkTargetSha(project, 'main')).toBeNull()
  })

  it('moves when the trunk gains a commit, which is the signal itself', async () => {
    const project = makeProject()
    const before = await worktrees.trunkTargetSha(project, 'main')
    writeFileSync(join(project.root, 'straight-to-trunk.txt'), 'as t17 did\n')
    git(project.root, 'add', '-A')
    git(project.root, 'commit', '-m', 'a commit no branch ever saw')
    const after = await worktrees.trunkTargetSha(project, 'main')
    expect(after).not.toBe(before)

    // ⭐ And the operator is told *what* appeared, because "the trunk moved" is not actionable on
    // its own — the first question anybody asks is which commits.
    const commits = await worktrees.trunkCommitsSince(project, before!, after!)
    expect(commits).toHaveLength(1)
    expect(commits[0]).toContain('a commit no branch ever saw')
  })

  it('reads the branch, not a tag that happens to share its name', async () => {
    // ⭐ `git rev-parse main` is ambiguous when a tag `main` also exists, and git resolves the tag.
    // A tag does not move, so the tripwire would compare the branch's old position against a
    // constant and never fire again — silently, on the one project unlucky enough to name a tag
    // after its trunk. `--verify refs/heads/<target>` is what makes the read unambiguous.
    const project = makeProject()
    const first = await worktrees.trunkTargetSha(project, 'main')
    git(project.root, 'tag', 'main')
    writeFileSync(join(project.root, 'after-the-tag.txt'), 'moved on\n')
    git(project.root, 'add', '-A')
    git(project.root, 'commit', '-m', 'the branch moved past the tag')

    const now = await worktrees.trunkTargetSha(project, 'main')
    expect(now).not.toBe(first)
    expect(now).toBe(git(project.root, 'rev-parse', 'refs/heads/main'))
  })

  it('lists nothing between a commit and itself', async () => {
    const project = makeProject()
    const sha = await worktrees.trunkTargetSha(project, 'main')
    expect(await worktrees.trunkCommitsSince(project, sha!, sha!)).toEqual([])
  })

  it('answers with an empty list rather than throwing on a range git cannot resolve', async () => {
    // ⛔ This runs inside the finish path. A bad range must not take a completing task down with it.
    const project = makeProject()
    expect(await worktrees.trunkCommitsSince(project, 'deadbeef', 'cafebabe')).toEqual([])
  })
})

// --------------------------------------------------------------- what counts as landed

/**
 * A project whose trunk has an `origin` to push to, which is the normal case and the one the
 * unlanded count used to get wrong.
 *
 * ⛔ A real bare repository, cloned into and pushed to. The whole defect lives in the difference
 * between `main` and `origin/main`, so a fixture with no remote cannot express it — which is
 * precisely why the original suite did not catch this.
 */
describe('what counts as landed', () => {
  it('measures against origin/<target> when there is a remote', async () => {
    // ⛔ Measured 2026-08-29 on t22. Landing pushes and never moves the local ref, and an agent may
    // push to `origin/main` itself — this repo's own /commit skill tells it to. Counting against the
    // local `main` called work that had already shipped "unlanded", which is how `decideFinish` said
    // `land` and `landTask` said `nothing-to-land` 109ms apart on the same branch.
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    const branch = worktrees.branchNameFor(22, 'push my own work')
    await worktrees.prepareWorkspace(project, ws!, branch)
    writeFileSync(join(ws!.path, 'shipped.txt'), 'the agent pushed this itself\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'work the agent landed on its own')
    git(ws!.path, 'push', 'origin', 'HEAD:main')

    const state = await worktrees.workspaceState(ws!.path, 'main')
    expect(state.landedRef).toBe('origin/main')
    expect(state.unlandedCommits).toBe(0)
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('says how far the local target is behind, which is why the work looks missing', async () => {
    // ⭐ The number that explains the confusion. The branch is finished and the operator's checkout
    // does not have it, and those two facts are only reconcilable if somebody says the second one.
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(22, 'a task'))
    writeFileSync(join(ws!.path, 'shipped.txt'), 'pushed straight to origin\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'one commit that never touched the local trunk')
    git(ws!.path, 'push', 'origin', 'HEAD:main')

    const state = await worktrees.workspaceState(ws!.path, 'main')
    expect(state.targetBehind).toBe(1)
    expect(git(project.root, 'rev-parse', 'main')).not.toBe(git(project.root, 'rev-parse', 'origin/main'))
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('still counts work that has reached neither the trunk nor the remote', async () => {
    // ⚠️ The half that must not move. Widening what counts as landed is only safe if unpushed work
    // is still unlanded — otherwise the fix silently completes tasks whose commits exist nowhere but
    // a pooled worktree that is about to be reused.
    const project = makeProjectWithRemote()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(23, 'unpushed'))
    writeFileSync(join(ws!.path, 'local-only.txt'), 'committed, never pushed\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'work that exists only here')

    const state = await worktrees.workspaceState(ws!.path, 'main')
    expect(state.unlandedCommits).toBe(1)
    expect(state.targetBehind).toBe(0)
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('falls back to the local target in a repo with no remote', async () => {
    // ⚠️ A repo with no origin is a normal thing to work in and must not become uncountable.
    const project = makeProject()
    const ws = await worktrees.claimWorkspace(project, 'session-1')
    await worktrees.prepareWorkspace(project, ws!, worktrees.branchNameFor(24, 'no remote here'))
    writeFileSync(join(ws!.path, 'local.txt'), 'nowhere to push\n')
    git(ws!.path, 'add', '-A')
    git(ws!.path, 'commit', '-m', 'a commit in a remoteless repo')

    const state = await worktrees.workspaceState(ws!.path, 'main')
    expect(state.landedRef).toBe('main')
    expect(state.unlandedCommits).toBe(1)
    expect(state.targetBehind).toBe(0)
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

/**
 * Picking a task back up after its branch was retired.
 *
 * ⭐ The other half of deleting the branch. A finish that lands nothing now removes the ref, so
 * "continue this task" has to mean something afterwards — and it does, in both directions a task can
 * be resumed: a cold dispatch through `prepareWorkspace` and a warm one through
 * `switchResidentBranch`. Both already re-cut a missing branch; what was never checked is that they
 * cut it from the ref the work actually landed on, which is the difference between resuming *on top
 * of* the finished work and resuming *behind* it.
 *
 * ⚠️ The branch is retired here with plain git rather than by calling landing, so this stays a test
 * of the resume and not of the finish. What landing does to the ref is landing.test.ts's business.
 */

describe('a pool member whose .git pointer an agent rewrote', () => {
  const text = (path: string): string => readFileSync(path, 'utf8').trim()
  /** The agent's rewrite: a spelling the other side of a WSL boundary can open and this side cannot. */
  const breakPointer = (workspace: string): void => {
    // ⚠️ Removed and recreated: git hides the file, and Node cannot truncate a hidden file in place.
    rmSync(join(workspace, '.git'))
    writeFileSync(join(workspace, '.git'), 'gitdir: /mnt/c/somewhere/.git/worktrees/ws1\n')
  }

  it('is created with a relative pointer, which git follows from either side of a WSL boundary', async () => {
    const project = makeProject(1)
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    const pointer = text(join(ws!.path, '.git'))
    expect(pointer).toMatch(/^gitdir: \.\.\//)
    expect(pointer).not.toMatch(/^gitdir: [A-Za-z]:|^gitdir: \//)
    // ⚠️ Not compared to the pool path: on Windows the temp dir comes back in 8.3 form.
    expect(existsSync(git(ws!.path, 'rev-parse', '--absolute-git-dir'))).toBe(true)
    expect(() => git(ws!.path, 'status', '--porcelain')).not.toThrow()
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('is repaired before it is parked, so the branch is free for the next dispatch', async () => {
    const project = makeProject(2)
    const branch = 'warmstart/t410-there-are-multiple-ui-fixes'
    const first = await worktrees.claimWorkspace(project, 'run-1')
    expect((await worktrees.prepareWorkspace(project, first!, branch)).ok).toBe(true)
    writeFileSync(join(first!.path, 'work.txt'), 'the agent got this far\n')

    breakPointer(first!.path)
    expect(() => git(first!.path, 'status')).toThrow()

    // The release parks the slot: repaired first, then its work committed to the branch and detached.
    const rescue = await worktrees.parkWorkspace(project, first!.path)
    expect(rescue?.kind).toBe('commit')
    expect(git(first!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    expect(text(join(first!.path, '.git'))).toMatch(/^gitdir: \.\.\//)

    // Reassign: the other slot takes the branch, which used to fail as "already used by worktree".
    const second = await worktrees.claimWorkspace(project, 'run-2')
    worktrees.releaseWorkspace(first!.claimId)
    expect(second!.path).not.toBe(first!.path)
    const prepared = await worktrees.prepareWorkspace(project, second!, branch)
    expect(prepared.ok).toBe(true)
    expect(git(second!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(existsSync(join(second!.path, 'work.txt'))).toBe(true)
    worktrees.releaseWorkspace(second!.claimId)
  })

  it('is repaired by prepare too, when the park never ran', async () => {
    const project = makeProject(2)
    const branch = 'warmstart/t410-reassigned-after-a-crash'
    const first = await worktrees.claimWorkspace(project, 'run-1')
    expect((await worktrees.prepareWorkspace(project, first!, branch)).ok).toBe(true)
    breakPointer(first!.path)
    // Released without a park - the daemon died, say - so the slot still holds the branch.
    const second = await worktrees.claimWorkspace(project, 'run-2')
    worktrees.releaseWorkspace(first!.claimId)
    expect(second!.path).not.toBe(first!.path)
    // `parkOtherHolders` has to open ws1 to step it off the branch; that is where the repair lands.
    const prepared = await worktrees.prepareWorkspace(project, second!, branch)
    expect(prepared.ok).toBe(true)
    expect(git(second!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(git(first!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    worktrees.releaseWorkspace(second!.claimId)
  })
})

/**
 * The trunk's own config, and the two landings a leaked `GIT_DIR` cost.
 *
 * ⛔ Measured on t446 and t447, 2026-09-14. Both finished their work and both stopped at *"the trunk
 * could not be read: … fatal: Invalid path '/mnt': No such file or directory"*. The trunk's
 * `.git/config` had grown `[core] worktree = /mnt/c/Dev/warmstart_workspaces/ws3`, written by an
 * `npm test` a bridged Muse Code run made in ws3: the daemon exported `GIT_DIR`/`GIT_WORK_TREE` into
 * that agent's whole environment, and every `git init` the suite's fixtures ran in a temporary
 * directory re-initialised *this* repository instead — `git init` under a foreign `GIT_DIR` writes
 * `core.worktree = $GIT_WORK_TREE` into the common config, which for a linked worktree is the
 * trunk's. Test commits landed on the task branch and a fixture's `user.name` in the trunk config
 * the same way. Reproduced here with one `git init`, exactly as the transcript showed it.
 *
 * ⚠️ Real git: the defect is what git does with a `core.worktree` it cannot enter, and the recovery
 * is the file, because git will not answer `git config --unset` about such a repository either.
 */
describe('a trunk whose config a leaked GIT_DIR poisoned', () => {
  const config = (root: string): string => readFileSync(join(root, '.git', 'config'), 'utf8')
  const gitDirOf = (workspace: string): string => git(workspace, 'rev-parse', '--absolute-git-dir')

  /** What the agent's `npm test` did: a fixture's `git init`, with this worktree's variables leaked. */
  const initElsewhereUnder = (workspace: string): void => {
    const elsewhere = mkdtempSync(join(dir, 'fixture-'))
    const env = { ...process.env, GIT_DIR: gitDirOf(workspace), GIT_WORK_TREE: workspace }
    execFileSync('git', ['init', '-q'], { cwd: elsewhere, env, stdio: 'ignore' })
    execFileSync('git', ['config', 'user.name', 'fixture'], { cwd: elsewhere, env, stdio: 'ignore' })
  }

  it('is what one git init under the leaked variables does to it', async () => {
    const project = makeProject(1)
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    expect((await worktrees.prepareWorkspace(project, ws!, 'warmstart/t446-multiple-things-to-fix')).ok).toBe(true)
    initElsewhereUnder(ws!.path)
    // The trunk now believes its work tree is the pool member, and carries the fixture's identity.
    expect(config(project.root)).toMatch(/^\s*worktree = /m)
    expect(git(project.root, 'rev-parse', '--show-toplevel').toLowerCase()).toBe(
      git(ws!.path, 'rev-parse', '--show-toplevel').toLowerCase()
    )
    const removed = worktrees.repairTrunkConfig(project)
    expect(removed).not.toBeNull()
    expect(config(project.root)).not.toMatch(/worktree = /)
    // Only the one key: the identity it also wrote is the operator's to judge, and stays.
    expect(config(project.root)).toMatch(/name = fixture/)
    expect(git(project.root, 'rev-parse', '--show-toplevel').toLowerCase()).not.toBe(
      git(ws!.path, 'rev-parse', '--show-toplevel').toLowerCase()
    )
    expect(git(project.root, 'status', '--porcelain')).toBe('')
    expect(worktrees.repairTrunkConfig(project)).toBeNull()
    worktrees.releaseWorkspace(ws!.claimId)
  })

  it('is repaired before a prepare, a park, or a base lookup asks the trunk anything', async () => {
    const project = makeProject(2)
    const branch = 'warmstart/t447-rename-abstract-to-summary'
    const first = await worktrees.claimWorkspace(project, 'run-1')
    expect((await worktrees.prepareWorkspace(project, first!, branch)).ok).toBe(true)

    // The spelling t446 actually left: a path from the other side of a WSL boundary, which git on
    // this side cannot enter at all — `rev-parse` itself fails, so nothing downstream could recover.
    const poisoned = config(project.root).replace('[core]', '[core]\n\tworktree = /mnt/c/somewhere/ws1')
    writeFileSync(join(project.root, '.git', 'config'), poisoned)
    expect(() => git(project.root, 'rev-parse', '--abbrev-ref', 'HEAD')).toThrow()

    // The base lookup is the first thing a dispatch does, and it used to answer HEAD to a trunk it
    // could not read, as if that were a fact.
    expect(await worktrees.trunkBaseRef(project)).toBe('main')
    expect(config(project.root)).not.toMatch(/worktree = /)

    writeFileSync(join(project.root, '.git', 'config'), poisoned)
    const rescue = await worktrees.parkWorkspace(project, first!.path)
    expect(rescue).toBeNull()
    expect(git(first!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    expect(config(project.root)).not.toMatch(/worktree = /)

    writeFileSync(join(project.root, '.git', 'config'), poisoned)
    const second = await worktrees.claimWorkspace(project, 'run-2')
    worktrees.releaseWorkspace(first!.claimId)
    const prepared = await worktrees.prepareWorkspace(project, second!, branch)
    expect(prepared.ok).toBe(true)
    expect(git(second!.path, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    expect(config(project.root)).not.toMatch(/worktree = /)
    worktrees.releaseWorkspace(second!.claimId)
  })

  it('keeps a core.worktree that names the trunk itself, and leaves a trunk that is a worktree alone', async () => {
    const project = makeProject(1)
    const own = config(project.root).replace('[core]', `[core]\n\tworktree = ${project.root.split('\\').join('/')}`)
    writeFileSync(join(project.root, '.git', 'config'), own)
    expect(worktrees.repairTrunkConfig(project)).toBeNull()
    expect(config(project.root)).toBe(own)
    expect(git(project.root, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('main')
    // `..` is how git itself spells it for a separate git directory: relative to the git dir.
    const relativeOwn = config(project.root).replace(/worktree = .*/, 'worktree = ..')
    writeFileSync(join(project.root, '.git', 'config'), relativeOwn)
    expect(worktrees.repairTrunkConfig(project)).toBeNull()
    expect(config(project.root)).toBe(relativeOwn)
    writeFileSync(join(project.root, '.git', 'config'), own.replace(/\n\tworktree = .*/, ''))

    // A project whose root is itself a linked worktree has no config of its own to repair.
    const ws = await worktrees.claimWorkspace(project, 'run-1')
    expect(worktrees.repairTrunkConfig({ root: ws!.path, vcs: 'git' })).toBeNull()
    worktrees.releaseWorkspace(ws!.claimId)
  })
})

/**
 * The second pointer file. `worktree add` writes `.git/worktrees/ws1/gitdir` as an absolute path to
 * `<worktree>/.git`, and WSL git, which cannot open `C:/…`, called every pool member **prunable** on
 * 2026-09-14 — one `git worktree prune` from that side away from losing the pool's admin directories.
 * `git worktree repair --relative-paths` (git ≥ 2.48) rewrites both files; measured against
 * git 2.54 (Windows) and 2.53 (WSL), the listing is clean afterwards on both sides and a commit made
 * from WSL is visible from Windows. Windows only: it is the platform with two gits reading one pool,
 * and git records the choice in the trunk's config as an extension a git older than 2.48 refuses.
 */

describe('a branch whose content reached the trunk under different SHAs', () => {
  const commitFile = (root: string, name: string, body: string, subject: string): void => {
    writeFileSync(join(root, name), body)
    git(root, 'add', '-A')
    git(root, 'commit', '-m', subject)
  }

  it('recognises a squash merge by its tip tree, where git cherry sees only new commits', async () => {
    // ⛔ Measured first: `git cherry` marks both squashed commits `+`, because no single
    // upstream commit carries either individual diff. The tree match is what proves it.
    const project = makeProject()
    git(project.root, 'checkout', '-b', 'warmstart/t948-squashed')
    commitFile(project.root, 'a.txt', 'first\n', 'first half of the work')
    commitFile(project.root, 'b.txt', 'second\n', 'second half of the work')
    git(project.root, 'checkout', 'main')
    git(project.root, 'merge', '--squash', 'warmstart/t948-squashed')
    git(project.root, 'commit', '-m', 'squash the whole branch')

    const [found] = await worktrees.taskBranches(project, 'main')
    expect(found?.branch).toBe('warmstart/t948-squashed')
    // SHA reachability still counts both — that half did not move.
    expect(found?.ahead).toBe(2)
    expect(found?.contentLanded).toBe(true)
  })

  it('recognises cherry-picked commits as already upstream', async () => {
    // ⛔ The trunk moved on with its own commit beside the pick, so no trunk tree matches the
    // branch tip — only the per-commit patch equivalence proves it. (The squash case above
    // proves the reverse: cherry blind, tree match seeing.)
    const project = makeProject()
    git(project.root, 'checkout', '-b', 'warmstart/t948-picked')
    commitFile(project.root, 'picked.txt', 'ported work\n', 'work that will be picked')
    git(project.root, 'checkout', 'main')
    commitFile(project.root, 'other.txt', 'unrelated trunk work\n', 'the trunk moved on')
    git(project.root, 'cherry-pick', 'warmstart/t948-picked')

    const [found] = await worktrees.taskBranches(project, 'main')
    expect(found?.ahead).toBe(1)
    expect(found?.contentLanded).toBe(true)
  })

  it('still reports work the trunk has never seen', async () => {
    // ⚠️ The half that must not move: widening what counts as landed is only safe if genuinely
    // new work still reads unlanded.
    const project = makeProject()
    git(project.root, 'checkout', '-b', 'warmstart/t948-new')
    commitFile(project.root, 'new.txt', 'never ported\n', 'work nobody has')

    const [found] = await worktrees.taskBranches(project, 'main')
    expect(found?.ahead).toBe(1)
    expect(found?.contentLanded).toBe(false)
  })

  it('still reports a branch that mixes ported and new commits', async () => {
    // ⛔ One new commit anywhere in the branch means deleting it loses something — partial
    // equivalence is not equivalence.
    // ⚠️ The trunk moves first: a pick onto the identical parent in the identical second is the
    // identical commit, which would collapse the fixture to one commit, not two.
    const project = makeProject()
    git(project.root, 'checkout', '-b', 'warmstart/t948-mixed')
    commitFile(project.root, 'ported.txt', 'ported work\n', 'this half will be picked')
    git(project.root, 'checkout', 'main')
    commitFile(project.root, 'other.txt', 'unrelated trunk work\n', 'the trunk moved on')
    git(project.root, 'cherry-pick', 'warmstart/t948-mixed')
    git(project.root, 'checkout', 'warmstart/t948-mixed')
    commitFile(project.root, 'fresh.txt', 'brand new\n', 'this half is new')

    const [found] = await worktrees.taskBranches(project, 'main')
    expect(found?.ahead).toBe(2)
    expect(found?.contentLanded).toBe(false)
  })

  it('retires a content-landed branch and refuses a genuinely new one', async () => {
    const project = makeProject()
    git(project.root, 'checkout', '-b', 'warmstart/t948-retire')
    commitFile(project.root, 'r.txt', 'done\n', 'finished work')
    git(project.root, 'checkout', 'main')
    git(project.root, 'merge', '--squash', 'warmstart/t948-retire')
    git(project.root, 'commit', '-m', 'squash it')
    git(project.root, 'checkout', '-b', 'warmstart/t948-keep')
    commitFile(project.root, 'k.txt', 'live\n', 'unlanded work')
    // ⚠️ Neither branch may be checked out: a held branch refuses on the holder, which would
    // prove the wrong refusal here.
    git(project.root, 'checkout', 'main')

    const retired = await worktrees.retireStrandedBranch(project, 'warmstart/t948-retire', 'main')
    expect(retired).toEqual({ deleted: true })
    expect(git(project.root, 'branch', '--list', 'warmstart/t948-retire')).toBe('')

    const kept = await worktrees.retireStrandedBranch(project, 'warmstart/t948-keep', 'main')
    expect(kept.deleted).toBe(false)
    expect(kept.reason).toMatch(/does not have/)
    expect(git(project.root, 'branch', '--list', 'warmstart/t948-keep')).toContain('warmstart/t948-keep')
  })

  it('refreshes a stale origin ref before calling work unlanded', async () => {
    // ⛔ The other half of t948: the branch merged on the origin side (a GitHub merge, a push
    // from another checkout) while this machine's refs stood still. Nothing here fetches except
    // the call under test, so the first reading is the stale one the panel used to print.
    const project = makeProjectWithRemote()
    const remote = git(project.root, 'remote', 'get-url', 'origin')
    git(project.root, 'checkout', '-b', 'warmstart/t948-remote')
    commitFile(project.root, 'remote.txt', 'merged elsewhere\n', 'work merged off-machine')
    git(project.root, 'push', 'origin', 'warmstart/t948-remote')
    git(project.root, 'checkout', 'main')

    const elsewhere = join(dir, 'elsewhere')
    git(dir, 'clone', remote, 'elsewhere')
    git(elsewhere, 'config', 'user.name', 'agentyard test')
    git(elsewhere, 'config', 'user.email', 'test@example.invalid')
    git(elsewhere, 'merge', 'origin/warmstart/t948-remote', '-m', 'merge the branch')
    git(elsewhere, 'push', 'origin', 'main')

    const stale = await worktrees.taskBranches(project, 'main')
    expect(stale.find((b) => b.branch === 'warmstart/t948-remote')?.ahead).toBe(1)

    expect(await worktrees.refreshTargetRef(project, 'main')).toBe(true)
    const fresh = await worktrees.taskBranches(project, 'main')
    expect(fresh.find((b) => b.branch === 'warmstart/t948-remote')?.ahead).toBe(0)

    // ⚠️ Throttled: the second call inside five minutes does no network.
    expect(await worktrees.refreshTargetRef(project, 'main')).toBe(false)
  })

  it('leaves the stale reading alone when there is nothing to fetch', async () => {
    // ⚠️ A repo with no remote is ordinary, and an offline machine is not an error here.
    const project = makeProject()
    expect(await worktrees.refreshTargetRef(project, 'main')).toBe(false)
  })
})

