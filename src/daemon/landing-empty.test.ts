import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { messageBody } from './threadline.js'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

let h: LandingHarness
let dir: string
let projects: LandingHarness['projects']
let tasks: LandingHarness['tasks']
let landing: LandingHarness['landing']
let commits: LandingHarness['commits']
let worktrees: LandingHarness['worktrees']
let git: LandingHarness['git']
let makeRepo: LandingHarness['makeRepo']
let seedTask: LandingHarness['seedTask']
let seq = 0

beforeAll(async () => {
  h = await createLandingHarness()
  ;({ dir, projects, tasks, landing, commits, worktrees, git, makeRepo } = h)
  seedTask = (branch: string) => {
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
})

beforeEach(() => {
  landing.clearCheckCache()
})

afterAll(() => {
  h.teardown()
})


describe('a task that produced no commits', () => {
  it('does not claim to have landed the commit that was already there', async () => {
    const { project, taskId, root } = seedTask('warmstart/t1-question')
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t1-question'
    })
    expect(result.ok).toBe(false)
    expect(result.commit).toBeUndefined()
    expect(tasks.getTask(taskId)?.status).toBe('awaiting_human')
  })

  it('says no work landed and asks human how to proceed', async () => {
    const { project, taskId, root } = seedTask('warmstart/t2-question')
    await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t2-question'
    })
    const said = tasks.messagesFor(taskId).map(messageBody).join('\n')
    expect(said).toContain('Not landed')
    expect(said).toContain('made no commits')
    // ⭐ And that this can be the right outcome, with the one press that accepts it (t734).
    expect(said).toContain('That can be intentional')
    expect(said).toContain('Press **Complete** to accept it')
    // ⛔ And never the sentence that started this. "Landed as <sha>" is what somebody skims.
    expect(said).not.toContain('Landed as')
  })

  it('says it on one line, and keeps the explanation behind the line rather than dropping it', async () => {
    // ⛔ A system message is a one-liner with its basis in `detail`. The line is what a person skims;
    //    the detail is what they open, and what the resolve buttons read back (`messageBody`). A
    //    shortening that dropped the explanation would leave the thread saying *what* without *why*.
    const { project, taskId, root } = seedTask('warmstart/t4-question')
    await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t4-question'
    })
    const line = tasks.messagesFor(taskId).find((m) => m.role === 'system' && m.text.startsWith('Not landed'))
    expect(line?.text).toBe('Not landed: the agent made no commits')
    expect(line?.event).toBe('landing.failed')
    expect(line?.detail).toContain('holds nothing `main` does not already have')
    expect(line?.detail).toContain('a question answered, or a decision that nothing needed to change')
    expect(line?.detail).toContain('The branch has been kept until you press Complete')
  })

  it('guards against empty commits by going to awaiting_human so a person can review or close', async () => {
    // ⚠️ Empty commit guard: a task with 0 commits and no landed work enters awaiting_human
    // so a human can ask further questions or mark it completed.
    const { project, taskId, root } = seedTask('warmstart/t3-question')
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t3-question'
    })
    expect(result.ok).toBe(false)
    expect(tasks.getTask(taskId)?.status).toBe('awaiting_human')
    expect(tasks.getTask(taskId)?.holdReason).toBe('the agent made no commits — Complete accepts that, or reply to continue')
  })

  it('still defers to a task that asked to be checked', async () => {
    // ⛔ "Nothing landed" is an outcome its author wanted to see before it was called done. Skipping
    // the review because the diff turned out empty decides that for them.
    const { project, taskId, root } = seedTask('warmstart/t4-verify')
    tasks.updateTask(taskId, { verification: 'required' })
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t4-verify'
    })
    expect(result.nothingToLand).toBeUndefined()
    expect(tasks.getTask(taskId)?.status).toBe('awaiting_human')
  })
})

/**
 * ⛔ **t731, 2026-09-26: an empty branch on a trunk ahead of its remote was "landed".**
 *
 * t731 answered a question and committed nothing. inkland's local `main` was 5 commits ahead of
 * `origin/main`, and the branch was cut from local `main`, so `origin/main..branch` counted those 5
 * as the branch's. The finish chose `land`, the rebase and fast-forward moved nothing, and the thread
 * said *"Landed as `ab96d6f5` onto `main`"* — t729's commit — and recorded it in `task_commits` as
 * t731's, where the quality review would have graded it. A real remote, because the whole shape is
 * *the local trunk is ahead of origin* and nothing else builds it.
 */
describe('an empty branch on a trunk ahead of its remote (t731)', () => {
  afterEach(() => {
    vi.restoreAllMocks()
  })

  /** A trunk with `ahead` unpushed commits of other tasks, and an empty branch cut from it. */
  function seedAhead(ahead = 2): { project: Project; taskId: string; root: string; ws: string; branch: string; tip: string } {
    seq += 1
    const root = makeRepo(`ahead${seq}`)
    const remote = join(dir, `ahead-remote${seq}.git`)
    git(dir, 'init', '--bare', '--initial-branch=main', remote)
    git(root, 'remote', 'add', 'origin', remote)
    git(root, 'push', '-u', 'origin', 'main')
    // ⚠️ Local-only landings, as `commit-and-merge` leaves them. Other tasks' work, not this one's.
    for (let i = 0; i < ahead; i++) {
      writeFileSync(join(root, `earlier-${i}.txt`), `${i}\n`)
      git(root, 'add', '-A')
      git(root, 'commit', '-m', `an earlier task's landing ${i}`)
    }
    const tip = git(root, 'rev-parse', 'main')
    const project = projects.addProject({ root })
    const task = tasks.createTask({ title: `ahead ${seq}`, projectId: project.id, createdBy: { kind: 'human' } })
    const branch = `warmstart/t${seq}-a-question`
    const ws = join(dir, `ahead${seq}-ws`)
    git(root, 'worktree', 'add', '-b', branch, ws, 'main')
    return { project, taskId: task.id, root, ws, branch, tip }
  }

  it('measures the branch as holding nothing of its own', async () => {
    const { ws, branch } = seedAhead(5)
    // Five is what `origin/main..branch` says, and it is the trunk's backlog, not the branch's work.
    expect(git(ws, 'rev-list', '--count', `origin/main..${branch}`)).toBe('5')
    const state = await worktrees.workspaceState(ws, 'main')
    expect(state.unlandedCommits).toBe(0)
    expect(state.landedRef).toBe('origin/main')
  })

  it('is not landed, not attributed, and says the agent made no commits', async () => {
    const { project, taskId, root, ws, branch, tip } = seedAhead()
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(result.ok).toBe(false)
    expect(result.noCommits).toBe(true)
    expect(result.commit).toBeUndefined()
    const said = tasks.messagesFor(taskId).map(messageBody).join('\n')
    // ⛔ The sentence that started this, naming somebody else's commit.
    expect(said).not.toContain('Landed as')
    expect(said).toContain('the agent made no commits')
    expect(said).toContain('That can be intentional')
    // Nothing recorded as this task's, so nothing for a review to grade.
    expect(commits.taskCommits(taskId)).toEqual([])
    expect(tasks.requireTask(taskId).landedHeadSha).toBeNull()
    // The trunk is exactly where it was and the branch is kept for the person to decide.
    expect(git(root, 'rev-parse', 'main')).toBe(tip)
    expect(git(root, 'rev-parse', '--verify', branch)).toBe(tip)
    const task = tasks.requireTask(taskId)
    expect(task.status).toBe('awaiting_human')
    expect(task.holdReason).toBe('the agent made no commits — Complete accepts that, or reply to continue')
  }, 30_000)

  it('is not reported as landed even when the guard cannot measure (the backstop)', async () => {
    // ⚠️ A guard that cannot read `commitsOnlyOn` falls back to the old `origin/main..branch` count —
    // exactly t731's miscount — so the strategy really runs: rebase, checks, fast-forward. What it
    // produces is a tip equal to its own base, and that must never become *"Landed as <sha>"*.
    const { project, taskId, root, ws, branch, tip } = seedAhead()
    vi.spyOn(worktrees, 'commitsOnlyOn').mockRejectedValue(new Error('git could not count'))
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(result.ok).toBe(false)
    expect(result.noCommits).toBe(true)
    const said = tasks.messagesFor(taskId).map(messageBody).join('\n')
    expect(said).not.toContain('Landed as')
    expect(commits.taskCommits(taskId)).toEqual([])
    expect(tasks.requireTask(taskId).landedHeadSha).toBeNull()
    expect(git(root, 'rev-parse', 'main')).toBe(tip)
    expect(tasks.requireTask(taskId).status).toBe('awaiting_human')
  }, 30_000)

  it('still lands, and attributes, the one commit a branch on that trunk did write', async () => {
    const { project, taskId, root, ws, branch, tip } = seedAhead()
    writeFileSync(join(ws, 'mine.txt'), 'this task’s work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'the work this task did')
    const mine = git(ws, 'rev-parse', 'HEAD')
    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(result.ok, result.reason).toBe(true)
    expect(result.commit).toBe(mine)
    expect(git(root, 'rev-parse', 'main')).toBe(mine)
    expect(git(root, 'rev-parse', 'main^')).toBe(tip)
    expect(commits.taskCommits(taskId).map((c) => c.sha)).toEqual([mine])
  }, 30_000)
})

/**
 * ⭐ **Complete on an empty branch retires it** (t734). The operator accepts the guard's outcome and
 * the branch — which holds nothing — goes, so a later reply starts from a fresh one. ⛔ It deletes a
 * name, never work: a commit, a stash or an uncommitted file anywhere on it keeps it.
 */
describe('retiring an empty branch a person accepted', () => {
  function seedBranch(): { project: Project; root: string; branch: string } {
    seq += 1
    const root = makeRepo(`retire${seq}`)
    const project = projects.addProject({ root })
    const branch = `warmstart/t${seq}-accepted`
    git(root, 'branch', branch)
    return { project, root, branch }
  }
  const exists = (root: string, branch: string): boolean => {
    try {
      git(root, 'rev-parse', '--verify', '--quiet', `refs/heads/${branch}`)
      return true
    } catch {
      return false
    }
  }

  it('deletes a branch that holds nothing', async () => {
    const { project, root, branch } = seedBranch()
    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(true)
    expect(exists(root, branch)).toBe(false)
  })

  it('deletes an empty branch on a trunk ahead of its remote — the t731 shape', async () => {
    seq += 1
    const root = makeRepo(`retire-ahead${seq}`)
    const remote = join(dir, `retire-remote${seq}.git`)
    git(dir, 'init', '--bare', '--initial-branch=main', remote)
    git(root, 'remote', 'add', 'origin', remote)
    git(root, 'push', '-u', 'origin', 'main')
    writeFileSync(join(root, 'earlier.txt'), 'x\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', "an earlier task's landing")
    const project = projects.addProject({ root })
    const branch = `warmstart/t${seq}-accepted`
    git(root, 'branch', branch)
    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(true)
    expect(exists(root, branch)).toBe(false)
  })

  it('keeps a branch with a commit of its own', async () => {
    const { project, root, branch } = seedBranch()
    git(root, 'switch', branch)
    writeFileSync(join(root, 'work.txt'), 'work\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'real work')
    git(root, 'switch', 'main')
    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(false)
    expect(exists(root, branch)).toBe(true)
  })

  it('keeps a branch something was stashed off', async () => {
    const { project, root, branch } = seedBranch()
    git(root, 'switch', branch)
    writeFileSync(join(root, 'README.md'), '# changed\n')
    git(root, 'stash', 'push', '-m', 'interrupted run')
    git(root, 'switch', 'main')
    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(false)
    expect(exists(root, branch)).toBe(true)
  })

  it('never switches the operator’s own checkout off a task branch', async () => {
    const { project, root, branch } = seedBranch()
    git(root, 'switch', branch)
    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(false)
    expect(git(root, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
    git(root, 'switch', 'main')
  })

  it('never deletes the target itself, and answers false for a branch that is not there', async () => {
    const { project } = seedBranch()
    expect(await landing.retireEmptyBranch(project, 'main', 'main')).toBe(false)
    expect(await landing.retireEmptyBranch(project, 'warmstart/t0-never-cut', 'main')).toBe(false)
  })

  it('takes the non-branching path for vcs=none without deleting the branch', async () => {
    const { project, root, branch } = seedBranch()
    const nonGitProject: Project = { ...project, vcs: 'none' }
    expect(await landing.retireEmptyBranch(nonGitProject, branch, 'main')).toBe(false)
    expect(exists(root, branch)).toBe(true)
  })
})

describe('a task that did commit something', () => {
  it('is not waved through as nothing to land', async () => {
    const { project, taskId, root } = seedTask('warmstart/t5-real')
    writeFileSync(join(root, 'new.txt'), 'a real change\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'a real change')

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t5-real'
    })
    // ⛔ The check is `rev-list --count main..branch`, so one commit is enough to reach the real
    // strategy. Whether that strategy then succeeds is landing's own business and is covered
    // end-to-end by the opt-in L4 run against a real remote.
    expect(result.nothingToLand).toBeUndefined()
    expect(tasks.messagesFor(taskId).map(messageBody).join('\n')).not.toContain('Nothing to land')
  })

  it('leaves uncommitted work to the refusal that says where it is', async () => {
    // ⚠️ A dirty workspace with no commits is *not* "nothing to land" — it is work that exists and
    // is about to be destroyed by the next dispatch into a pooled worktree. Collapsing the two
    // would replace an urgent warning with a shrug.
    const { project, taskId, root } = seedTask('warmstart/t6-dirty')
    writeFileSync(join(root, 'unsaved.txt'), 'not committed\n')

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t6-dirty'
    })
    expect(result.nothingToLand).toBeUndefined()
    expect(result.ok).toBe(false)
    expect(tasks.messagesFor(taskId).map(messageBody).join('\n')).toContain('uncommitted')
  })

  it('⛔ refuses a tip that is only the rescue of an interrupted run', async () => {
    // ⛔ t91/t92, 2026-09-01. A preempted run's uncommitted work is now committed onto its branch so
    // the next run inherits it — which leaves a **clean** workspace holding a commit nobody compiled.
    // `isClean` waves that through, `rev-list --count` counts it as a commit to land, and every step
    // after it succeeds. Landing has to know the difference between work and a rescue of work.
    const { project, taskId, root } = seedTask('warmstart/t7-rescued')
    writeFileSync(join(root, 'half-done.txt'), 'as far as it got\n')
    git(root, 'add', '-A')
    git(
      root,
      'commit',
      '-m',
      'wip: 1 file(s) an interrupted run left behind\n\nMulti-Agent-Controller-Rescue: 1'
    )

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t7-rescued'
    })
    expect(result.ok).toBe(false)
    expect(result.reason).toContain('rescued')
    expect(git(root, 'rev-parse', 'main')).not.toBe(git(root, 'rev-parse', 'HEAD'))
  })

  it('lands once the run has finished something on top of the rescue', async () => {
    // ⚠️ The mirror case, and the reason the check reads only the tip: a rescue somebody built on is
    // ordinary history, and the project checks are what judge the result.
    const { project, taskId, root } = seedTask('warmstart/t8-rescued-then-finished')
    writeFileSync(join(root, 'half-done.txt'), 'as far as it got\n')
    git(root, 'add', '-A')
    git(
      root,
      'commit',
      '-m',
      'wip: 1 file(s) an interrupted run left behind\n\nMulti-Agent-Controller-Rescue: 1'
    )
    writeFileSync(join(root, 'half-done.txt'), 'and then it was finished\n')
    git(root, 'commit', '-am', 'finish it')

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t8-rescued-then-finished'
    })
    expect(result.reason ?? '').not.toContain('rescued')
  })
})

/**
 * The branch a finish leaves behind.
 *
 * ⛔ Measured 2026-08-29. t22's agent pushed its own commit to `origin/main` — which is what this
 * repo's `/commit` skill tells a worktree to do, and therefore the *normal* outcome here rather than
 * an edge case. The finish correctly reported that there was nothing left to land, and then left
 * `warmstart/t22-…` sitting in the pool: a branch whose every commit was already on the
 * target, kept alive by nothing but the absence of a line of code. The success path had deleted its
 * branch since the beginning; only the paths that land *nothing* forgot to.
 *
 * ⚠️ Real git throughout. The whole question is what `git branch -D` does in a repository with
 * worktrees, so a stubbed git would prove nothing.
 */

/** A task whose agent pushed its own work, the way `/commit` tells it to. The t22 shape. */
function seedPushedTask(branch: string): { project: Project; taskId: string; root: string } {
  const seeded = seedTask(branch)
  const remote = join(dir, `pushed-remote${seq}.git`)
  git(dir, 'init', '--bare', '--initial-branch=main', remote)
  git(seeded.root, 'remote', 'add', 'origin', remote)
  git(seeded.root, 'push', '-u', 'origin', 'main')
  writeFileSync(join(seeded.root, 'shipped.txt'), 'the agent pushed this itself\n')
  git(seeded.root, 'add', '-A')
  git(seeded.root, 'commit', '-m', 'work the agent landed on its own')
  // ⛔ A push, and no local ref move. That asymmetry is the whole point: `origin/main` now carries
  // the work and the operator's `main` does not.
  git(seeded.root, 'push', 'origin', 'HEAD:main')
  return seeded
}

describe('retiring the branch of a finish that landed nothing', () => {
  it('deletes it, because every commit on it is already in the base', async () => {
    const branch = 'warmstart/t30-retire'
    const { root } = seedTask(branch)
    const retired = await landing.finishWithoutLanding(root, branch, 'main')

    expect(retired.deleted).toBe(true)
    expect(() => git(root, 'rev-parse', '--verify', branch)).toThrow()
  })

  it('leaves the working tree on the same commit, so nothing moves under a live agent', async () => {
    // ⚠️ Detached at HEAD, not at the base. Detaching at the base would also free the name — and
    //    would silently change the files an agent may still be looking at.
    // ⚠️ The pushed shape on purpose: here the branch tip and the *local* `main` are different
    //    commits, so detaching at the base instead of at HEAD is a mutation this can actually see.
    //    With a branch level with `main` the two are indistinguishable and the test proves nothing.
    const branch = 'warmstart/t31-detach'
    const { root } = seedPushedTask(branch)
    const before = git(root, 'rev-parse', 'HEAD')
    expect(git(root, 'rev-parse', 'main')).not.toBe(before)

    await landing.finishWithoutLanding(root, branch, 'main')

    expect(git(root, 'rev-parse', 'HEAD')).toBe(before)
    expect(git(root, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
  })

  it('says what became of the branch, and names what a resumed task would start from', async () => {
    const branch = 'warmstart/t32-note'
    const { root } = seedTask(branch)
    const retired = await landing.finishWithoutLanding(root, branch, 'origin/main')

    expect(retired.note).toContain('deleted')
    expect(retired.note).toContain(branch)
    // ⭐ And the base, because "we deleted your branch" without saying what replaces it reads as loss.
    expect(retired.note).toContain('origin/main')
  })

  it('deletes a branch the workspace is not standing on', async () => {
    // A workspace parked between tasks is detached; the branch is still there and still dead.
    const branch = 'warmstart/t33-parked'
    const { root } = seedTask(branch)
    git(root, 'switch', '--detach', 'main')

    expect((await landing.finishWithoutLanding(root, branch, 'main')).deleted).toBe(true)
    expect(() => git(root, 'rev-parse', '--verify', branch)).toThrow()
  })

  it('leaves a branch another worktree still holds, and does not call that a failure', async () => {
    // ⛔ Untidy is not the same as broken. Git refuses to delete a branch checked out elsewhere, and
    //    a finish that reported failure over it would turn a successful task into a person's problem.
    const branch = 'warmstart/t34-held'
    const { root } = seedTask(branch)
    git(root, 'switch', '--detach', 'main')
    git(root, 'worktree', 'add', join(dir, 'holder-t34'), branch)

    const retired = await landing.finishWithoutLanding(root, branch, 'main')

    expect(retired.deleted).toBe(false)
    expect(retired.note).toBe('')
    expect(git(root, 'rev-parse', '--verify', branch)).toBeTruthy()
  })

  it('reports false for a branch that is not there, rather than throwing', async () => {
    const { root } = seedTask('warmstart/t35-gone')
    expect((await landing.finishWithoutLanding(root, 'no-such-branch', 'main')).deleted).toBe(false)
  })
})

describe('landTask on a branch with nothing left to land', () => {
  it('keeps the branch and asks human when no commits exist', async () => {
    const branch = 'warmstart/t36-question'
    const { project, taskId, root } = seedTask(branch)

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch
    })

    expect(result.ok).toBe(false)
    expect(tasks.getTask(taskId)?.status).toBe('awaiting_human')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  })

  it('does the same when the agent landed the work itself, which is the t22 shape', async () => {
    const branch = 'warmstart/t37-agent-pushed'
    const { project, taskId, root } = seedPushedTask(branch)

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch
    })

    expect(result.nothingToLand).toBe(true)
    expect(result.branchDeleted).toBe(true)
    const said = tasks.messagesFor(taskId).map(messageBody).join('\n')
    // ⛔ Names the ref it compared, tells the operator their trunk is behind, and says the branch is
    //    gone. Each on its own leaves a reasonable person with the wrong picture.
    expect(said).toContain('origin/main')
    expect(said).toContain('git pull')
    expect(said).toContain('deleted')
  })

  it('keeps the branch of a task that asked to be verified', async () => {
    // ⛔ The early return does not fire, so nothing is retired. A person is about to look at this.
    const branch = 'warmstart/t38-verify'
    const { project, taskId, root } = seedTask(branch)
    tasks.updateTask(taskId, { verification: 'required' })

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch
    })

    expect(result.branchDeleted).toBeUndefined()
    expect(git(root, 'rev-parse', '--verify', branch)).toBeTruthy()
  })

  it('deletes the branch only after the work has actually landed', async () => {
    const branch = 'warmstart/t39-real'
    const { project, taskId, root } = seedTask(branch)
    writeFileSync(join(root, 'new.txt'), 'a real change\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'a real change')

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch
    })

    // ⭐ The branch is gone here too - but because the work **landed**, which is what the success
    //    path has always done. The distinction the early return must not blur is *why*: this commit
    //    is on `main`, and a branch retired without that being true would be work thrown away.
    expect(result.nothingToLand).toBeUndefined()
    expect(result.commit).toBeTruthy()
    expect(git(root, 'rev-list', '--count', `main..${result.commit}`)).toBe('0')
  })

  it('keeps the branch when the workspace is dirty', async () => {
    // ⛔ The loudest case. Uncommitted work with no commits is *not* nothing to land, and deleting
    //    the branch under it would remove the only handle on where that work belongs.
    const branch = 'warmstart/t40-dirty'
    const { project, taskId, root } = seedTask(branch)
    writeFileSync(join(root, 'unsaved.txt'), 'not committed\n')

    const result = await landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch
    })

    expect(result.branchDeleted).toBeUndefined()
    expect(git(root, 'rev-parse', '--verify', branch)).toBeTruthy()
  })
})


