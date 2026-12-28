import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { isOpenConversation } from '@shared/tasks.js'
import { createConversationLandHarness, type ConversationLandHarness } from './conversationland.test-helpers.js'

let h: ConversationLandHarness
let tasks: ConversationLandHarness['tasks']
let worktrees: ConversationLandHarness['worktrees']
let conversationland: ConversationLandHarness['conversationland']
let finish: ConversationLandHarness['finish']
let taskcommits: ConversationLandHarness['taskcommits']
let git: ConversationLandHarness['git']
let seedConversation: ConversationLandHarness['seedConversation']
let commitInWorkspace: ConversationLandHarness['commitInWorkspace']
let landingTargetSha: ConversationLandHarness['landingTargetSha']

beforeAll(async () => {
  h = await createConversationLandHarness()
  ;({ tasks, worktrees, conversationland, finish, taskcommits, git, seedConversation, commitInWorkspace, landingTargetSha } = h)
})

afterAll(() => {
  h.teardown()
})

describe('a conversation that lands twice', () => {
  it('puts two commits on the target, on two numbered branches, and is still a conversation', async () => {
    const { project, taskId, workspace, root } = await seedConversation('land me twice')
    const first = tasks.requireTask(taskId)
    expect(first.branchUnit).toBe(1)
    expect(first.branch).toBe(`warmstart/t${first.seq}-land-me-twice`)

    commitInWorkspace(workspace, 'one.txt')
    const landed1 = await conversationland.landConversationWork(taskId)
    expect(landed1.reason ?? '').toBe('')
    expect(landed1.ok).toBe(true)
    expect(landed1.target).toBe('main')
    // ⛔ t677: the receipt carries previous **then** next. The agent committed on the first and
    // must commit next on the second — naming only the new branch reads as a restatement of the
    // one it is already on, and naming one branch twice sends it committing where it just landed.
    expect(landed1.branch).toBe(first.branch)
    expect(landed1.nextBranch).toBe(`warmstart/t${first.seq}.2-land-me-twice`)
    expect(landed1.branch).not.toBe(landed1.nextBranch)

    // ⛔ The branch actually moved under the agent: the workspace it is still sitting in is on the
    // new name. Recording it on the task without switching the tree would make every later `git`
    // call in that workspace commit to a branch the task no longer claims.
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(landed1.nextBranch)

    // ⭐ And the conversation is untouched: this is the whole feature.
    const between = tasks.requireTask(taskId)
    expect(isOpenConversation(between)).toBe(true)
    expect(between.finishPolicy).toBe('inherit')
    expect(between.status).toBe('awaiting_human')
    expect(between.branch).toBe(landed1.nextBranch)
    expect(between.branchUnit).toBe(2)

    // The second stretch of work, cut from the target the first landing moved.
    commitInWorkspace(workspace, 'two.txt')
    const landed2 = await conversationland.landConversationWork(taskId)
    expect(landed2.reason ?? '').toBe('')
    expect(landed2.ok).toBe(true)
    // The previous branch is the one the first landing cut — the chain, not a repeat.
    expect(landed2.branch).toBe(landed1.nextBranch)
    expect(landed2.nextBranch).toBe(`warmstart/t${first.seq}.3-land-me-twice`)
    expect(landed2.landedSha).not.toBe(landed1.landedSha)

    // ⛔ Two distinct commits on `main`, not one landed twice.
    const subjects = git(root, 'log', '--format=%s', 'main').split(/\r?\n/)
    expect(subjects).toContain('the agent wrote one.txt')
    expect(subjects).toContain('the agent wrote two.txt')

    // ⛔ Both are recorded against this task. `task_commits` is `insert or ignore` keyed on
    // (task, sha), so a task that lands twice *adds* a row rather than replacing one.
    expect(taskcommits.taskCommitShas(taskId)).toHaveLength(2)

    const after = tasks.requireTask(taskId)
    expect(isOpenConversation(after)).toBe(true)
    expect(after.status).toBe('awaiting_human')
    expect(after.branchUnit).toBe(3)
    expect(landingTargetSha(project)).toBe(landed2.landedSha)
  }, 30_000)

  it('writes one thread line per landing, in the shape the salvage parser reads', async () => {
    // ⛔ `salvageLandedCommits` matches system messages with `text like 'Landed as %'`, so the
    // headline shape is load-bearing and everything else goes in `detail`. A landing that
    // announced itself twice would be recovered twice.
    const { taskId, workspace } = await seedConversation('say it once')
    const before = tasks.requireTask(taskId)
    commitInWorkspace(workspace, 'said.txt')
    const landed = await conversationland.landConversationWork(taskId)
    expect(landed.ok).toBe(true)

    const headlines = tasks
      .messagesFor(taskId)
      .filter((m) => m.role === 'system' && m.text.startsWith('Landed as '))
    expect(headlines).toHaveLength(1)
    expect(headlines[0]?.text).toContain(`onto \`main\``)
    expect(headlines[0]?.text).not.toContain('continues on')
    expect(headlines[0]?.detail).toContain('continues on')
    // ⛔ t677: previous **then** next in the thread detail too — the retired branch first, the
    // branch to carry on in last, each exactly once.
    const detail = headlines[0]?.detail ?? ''
    expect(detail.indexOf(before.branch as string)).toBeGreaterThanOrEqual(0)
    expect(detail.indexOf(before.branch as string)).toBeLessThan(detail.indexOf('continues on'))
    expect(detail.indexOf(landed.nextBranch as string)).toBeGreaterThan(detail.indexOf('continues on'))
    // ⚠️ The clauses `landedMessage` composes are kept, off the line.
    expect(headlines[0]?.detail).toContain('Verified first: 1 project check passed')
  }, 45_000)
})

describe('a conversation whose tree was parked between turns', () => {
  it('⛔ lands from a borrowed workspace and gives it back, rather than answering "not holding a workspace"', async () => {
    // t481, 2026-09-16: a codex conversation's process exited at the end of its turn, the pool
    // member was parked onto `origin/main`, and Land answered "no workspace has the branch checked
    // out" about a branch carrying one clean commit.
    const { project, taskId, workspace, root } = await seedConversation('parked between turns')
    commitInWorkspace(workspace, 'parked.txt')
    await worktrees.parkWorkspace(project, workspace)
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')

    const landed = await conversationland.landConversationWork(taskId)
    expect(landed.reason ?? '').toBe('')
    expect(landed.ok).toBe(true)
    expect(git(root, 'log', '--format=%s', 'main')).toContain('the agent wrote parked.txt')

    // The borrowed slot goes back parked and unclaimed, and the next branch exists for the next turn.
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('HEAD')
    expect(worktrees.workspaceHeldBy(project, `land:${taskId}`)).toBeNull()
    const after = tasks.requireTask(taskId)
    expect(after.branch).toBe(landed.nextBranch)
    expect(await worktrees.branchExists(project, after.branch as string)).toBe(true)
    expect(isOpenConversation(after)).toBe(true)
  }, 45_000)
})

/**
 * Untracked files, and the landing they used to make impossible.
 *
 * ⛔ **t581, from t578 on 2026-09-20.** The operator had asked for backups before a re-render, the
 * agent made two directories of binaries and rightly kept them out of its commit, and from that
 * moment the tree was never pristine again — so `decideFinish` step 1 refused every landing with
 * *"2 file(s) are uncommitted"* about files nobody wanted committed, and the thread card drew Commit
 * and never Land. Pressing Commit re-sent the same instruction; the agent re-answered *"the commit
 * is ready to land"*; nothing landed. Measured off `C:\Dev\inkland_workspaces\ws3`: two `??` entries,
 * one commit ahead of `origin/main`.
 *
 * ⭐ The distinction this rests on was measured, not assumed (2026-09-20, scratch repository): a
 * rebase with untracked files present succeeds and leaves them untouched; a rebase with one tracked
 * modification refuses with *"cannot rebase: You have unstaged changes"*. So one half of
 * `git status --porcelain` can break a landing and the other cannot.
 */
describe('a conversation landing over files it is not taking with it', () => {
  it('⭐ lands the commit, and leaves every untracked file exactly where it was', async () => {
    const { taskId, workspace, root } = await seedConversation('backups stay behind')
    commitInWorkspace(workspace, 'shot.txt')
    mkdirSync(join(workspace, 'backup_2026-09-20'), { recursive: true })
    writeFileSync(join(workspace, 'backup_2026-09-20', 'old.bin'), 'binary\n')
    writeFileSync(join(workspace, 'notes.log'), 'sitting record\n')
    expect(git(workspace, 'status', '--porcelain').split(/\r?\n/)).toHaveLength(2)

    const landed = await conversationland.landConversationWork(taskId)
    expect(landed.reason ?? '').toBe('')
    expect(landed.ok).toBe(true)
    expect(git(root, 'log', '--format=%s', 'main')).toContain('the agent wrote shot.txt')

    // ⛔ Untouched, and still untracked: the landing moved the committed half and nothing else.
    expect(readFileSync(join(workspace, 'backup_2026-09-20', 'old.bin'), 'utf8')).toBe('binary\n')
    expect(readFileSync(join(workspace, 'notes.log'), 'utf8')).toBe('sitting record\n')
    expect(git(workspace, 'status', '--porcelain').split(/\r?\n/).sort()).toEqual([
      '?? backup_2026-09-20/',
      '?? notes.log'
    ])
    // ⭐ And the conversation carried on around them, onto the next numbered branch.
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(landed.nextBranch)
    expect(isOpenConversation(tasks.requireTask(taskId))).toBe(true)
  })

  it('⛔ still refuses a tracked modification, which is the half a rebase will not run over', async () => {
    const { taskId, workspace, root } = await seedConversation('mid edit')
    commitInWorkspace(workspace, 'edited.txt')
    writeFileSync(join(workspace, 'edited.txt'), 'edited again, not committed\n')

    const trunkBefore = git(root, 'rev-parse', 'main')
    const refused = await conversationland.landConversationWork(taskId)
    expect(refused.ok).toBe(false)
    expect(refused.reason).toMatch(/1 file\(s\) are uncommitted/)
    expect(git(root, 'rev-parse', 'main')).toBe(trunkBefore)
    expect(tasks.requireTask(taskId).branchUnit).toBe(1)
  })

  it('⛔ counts only the tracked half, so the reason names what is actually in the way', async () => {
    const { taskId, workspace } = await seedConversation('one of each')
    commitInWorkspace(workspace, 'both.txt')
    writeFileSync(join(workspace, 'both.txt'), 'modified\n')
    writeFileSync(join(workspace, 'spare.txt'), 'untracked\n')

    const refused = await conversationland.landConversationWork(taskId)
    expect(refused.ok).toBe(false)
    // ⚠️ One, not two. A message that counted the untracked file would send somebody looking for a
    // second problem that does not exist — and it is the exact sentence t578's operator was given.
    expect(refused.reason).toMatch(/^1 file\(s\) are uncommitted/)
  })

  it('⛔ a *finish* still counts both halves, because finishing gives the workspace back', () => {
    // ⛔ The blast radius of the relaxation above, pinned as an absence. `keepsWorkspace` is the
    // conversation-landing flag and nothing else may set it: a task that completes releases its
    // worktree to the pool, where untracked files are exactly the work the gate protects.
    const state = {
      path: 'C:\\ws',
      branch: 'warmstart/t9-work',
      dirtyFiles: [],
      untrackedFiles: ['backup/old.bin'],
      unlandedCommits: 1,
      targetBehind: 0,
      landedRef: 'main'
    } as never
    const task = { seq: 9, finishAskedAt: null, mandate: { allowed: ['land'] }, finishPolicy: 'commit-and-merge' } as never

    const finishing = finish.decideFinish({ task, project: null, state, hasChecks: true })
    expect(finishing.kind).toBe('ask-agent')
    expect('reason' in finishing && finishing.reason).toBe('1 file(s) are uncommitted')

    const landingAConversation = finish.decideFinish({
      task,
      project: null,
      state,
      hasChecks: true,
      policy: 'commit-and-merge',
      keepsWorkspace: true
    })
    expect(landingAConversation.kind).toBe('land')
  })
})

describe('a refusal moves nothing', () => {
  it('refuses a dirty tree, leaves the branch, the target and the task exactly as they were', async () => {
    const { taskId, workspace, root } = await seedConversation('half finished')
    commitInWorkspace(workspace, 'committed.txt')
    // ⚠️ A *tracked* modification since t581: an untracked file no longer refuses a conversation
    // landing, and this test is about what a refusal leaves behind rather than about which dirt
    // refuses. See the describe above for that distinction.
    writeFileSync(join(workspace, 'committed.txt'), 'edited after the commit\n')

    const before = tasks.requireTask(taskId)
    const trunkBefore = git(root, 'rev-parse', 'main')

    const refused = await conversationland.landConversationWork(taskId)
    expect(refused.ok).toBe(false)
    expect(refused.reason).toMatch(/uncommitted/i)
    expect(refused.landedSha).toBeUndefined()

    // ⛔ Nothing moved: not the trunk, not the branch, not the counter, not the task.
    expect(git(root, 'rev-parse', 'main')).toBe(trunkBefore)
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(before.branch)
    const after = tasks.requireTask(taskId)
    expect(after.branch).toBe(before.branch)
    expect(after.branchUnit).toBe(1)
    expect(after.status).toBe('awaiting_human')
    expect(isOpenConversation(after)).toBe(true)
    expect(taskcommits.taskCommitShas(taskId)).toEqual([])
  })

  it('refuses a branch with nothing on it rather than reporting a landing', async () => {
    const { taskId, root } = await seedConversation('nothing to say')
    const trunkBefore = git(root, 'rev-parse', 'main')
    const refused = await conversationland.landConversationWork(taskId)
    expect(refused.ok).toBe(false)
    expect(refused.reason).toMatch(/no commits/i)
    expect(git(root, 'rev-parse', 'main')).toBe(trunkBefore)
    expect(tasks.requireTask(taskId).branchUnit).toBe(1)
  })

  it('⛔ a refusal inside the landing itself neither parks the task nor writes to the thread', async () => {
    // ⛔ **The `quiet` half, and it is what the rest of the refusals cannot reach.** A dirty tree is
    // turned away by `decideFinish` before `landTask` runs at all; a **rescue tip** is refused by
    // `canLand` *inside* it, on the path that ordinarily rests the task at `awaiting_human` and
    // posts *"Not landed automatically: …"*. For a conversation both would be wrong: the person is
    // still typing and the run may still be blocked on the tool call that asked for this.
    const { taskId, workspace, root } = await seedConversation('rescued not finished')
    commitInWorkspace(workspace, 'real.txt')
    writeFileSync(join(workspace, 'interrupted.txt'), 'left loose by a preemption\n')
    git(workspace, 'add', '-A')
    git(workspace, 'commit', '-m', `wip: rescued\n\n${worktrees.RESCUE_TRAILER}: 1`)

    const messagesBefore = tasks.messagesFor(taskId).length
    const trunkBefore = git(root, 'rev-parse', 'main')

    const refused = await conversationland.landConversationWork(taskId)
    expect(refused.ok).toBe(false)
    expect(refused.reason).toMatch(/rescue/i)

    const after = tasks.requireTask(taskId)
    expect(after.status).toBe('awaiting_human')
    // ⚠️ `awaiting_human` is where this fixture already was, so the hold reason is the tell: a
    // landing that rested the task would have written one.
    expect(after.holdReason).toBeNull()
    expect(isOpenConversation(after)).toBe(true)
    expect(tasks.messagesFor(taskId)).toHaveLength(messagesBefore)
    expect(git(root, 'rev-parse', 'main')).toBe(trunkBefore)
  })

  it('⛔ refuses a level that lands nothing by falling back, never by landing under it', async () => {
    // ⚠️ `commit-only` is not a landing level. Rather than refuse an explicit ask outright, the
    // fallback is the fleet's own landing level — what is never allowed is treating `commit-only`
    // as though it merged.
    const { taskId, workspace, root } = await seedConversation('level fallback')
    commitInWorkspace(workspace, 'level.txt')
    const landed = await conversationland.landConversationWork(taskId, { finishPolicy: 'commit-only' })
    expect(landed.ok).toBe(true)
    expect(git(root, 'log', '--format=%s', 'main')).toContain('the agent wrote level.txt')
  })
})

