import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { isOpenConversation } from '@shared/tasks.js'

/**
 * Landing a conversation's work **without ending the conversation** — twice over.
 *
 * ⛔ **Real git, in a real repository, because the claim is about what is on a branch.** The thing
 * being pinned is that a conversation can land, keep talking, and land again — which is exactly the
 * shape a stubbed git cannot tell apart from landing once and doing nothing the second time. Both
 * landings have to leave a *distinct* commit on `main`, and the branch has to be a different name
 * each time, or the second landing is landing the first one's work again.
 *
 * ⛔ And the conversation has to be **unchanged** on the far side of it: `isOpenConversation` still
 * true, the finish policy still `inherit`, the status where it was. That is the whole point of the
 * feature and it is an absence, which is the kind of behaviour a refactor removes without noticing.
 */

let dir: string
let db: typeof import('./db.js')
let projects: typeof import('./projects.js')
let tasks: typeof import('./tasks.js')
let worktrees: typeof import('./worktrees.js')
let conversationland: typeof import('./conversationland.js')
let finish: typeof import('./finish.js')
let taskcommits: typeof import('./taskcommits.js')
let api: typeof import('./api/agent.js')
let workers: typeof import('./workers.js')

const git = (cwd: string, ...args: string[]): string =>
  execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

let seq = 0
let convoTemplate: string

interface Fixture {
  project: Project
  taskId: string
  workspace: string
  root: string
}

/**
 * A repository on `main`, a one-slot pool, and a conversation sitting in that slot on its own
 * branch — the state a conversation is in between turns.
 *
 * ⚠️ The project declares a check that passes everywhere. `decideFinish` refuses to land a project
 * with no `check` commands, which is condition 4 of the bar and is not what these tests are about.
 */
async function seedConversation(title = 'talk it through'): Promise<Fixture> {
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

/** Commit one file on whatever branch the conversation's workspace is currently on. */
function commitInWorkspace(workspace: string, name: string): void {
  writeFileSync(join(workspace, name), `${name}\n`)
  git(workspace, 'add', '-A')
  git(workspace, 'commit', '-m', `the agent wrote ${name}`)
}

beforeAll(async () => {
  // ⚠️ `realpath`, for the reason `mergebranch.test.ts` gives: git prints the long form of a
  // Windows path and the workspace pool stores what it was handed.
  dir = realpathSync.native(mkdtempSync(join(tmpdir(), 'agentyard-convoland-')))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  projects = await import('./projects.js')
  tasks = await import('./tasks.js')
  worktrees = await import('./worktrees.js')
  conversationland = await import('./conversationland.js')
  finish = await import('./finish.js')
  taskcommits = await import('./taskcommits.js')
  api = await import('./api/agent.js')
  workers = await import('./workers.js')
  db.openDb(join(dir, 'convoland.db'))
  convoTemplate = join(dir, '_tpl-convo')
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
      check: ['node --version'],
      landing: { target: 'main', finish: 'commit-and-merge' }
    })
  )
  writeFileSync(join(convoTemplate, 'README.md'), '# fixture\n')
  git(convoTemplate, 'add', '-A')
  git(convoTemplate, 'commit', '-m', 'initial')
})

afterAll(() => {
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  } catch {
    // Windows holds git pack files briefly; a leftover temp dir is harmless.
  }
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

describe('the agent.land RPC', () => {
  it('refuses a work task, because landing a work task is what finishing it does', async () => {
    const { project, workspace } = await seedConversation('not this one')
    const work = tasks.createTask({ title: 'ordinary work', projectId: project.id })
    const branch = worktrees.branchNameFor(work.seq, work.title)
    git(workspace, 'switch', '-c', branch)
    tasks.setStatus(work.id, 'awaiting_human', { branch })
    commitInWorkspace(workspace, 'work.txt')

    // ⛔ Through the RPC the tool actually calls, resolved session → open run → task, because that
    // resolution is the part that stops an agent naming a branch it was never given.
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w${work.seq}`, enabled: true })
    tasks.startRun({
      taskId: work.id,
      workerId: worker.id,
      sessionId: `s-${work.seq}`,
      projectId: project.id,
      quotaUnverified: false,
      costModelId: null
    })

    const refused = await api.apiAgent({} as never)['agent.land']({ sessionId: `s-${work.seq}` })
    expect(refused.ok).toBe(false)
    expect(refused.reason).toContain('not a conversation')
    expect(refused.reason).toContain('task_complete')

    // ⚠️ And nothing moved: the run is still open and the branch still carries its commit.
    expect(tasks.runForSession(`s-${work.seq}`)?.endedAt ?? null).toBeNull()
    expect(git(workspace, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe(branch)
  })

  it('refuses a session that is not working on a task, rather than guessing which one', async () => {
    const agent = api.apiAgent({} as never)
    await expect(agent['agent.land']({ sessionId: 'no-such-session' })).resolves.toEqual({
      ok: false,
      reason: 'this session is not working on a task'
    })
  })

  it('forwards prTitle, prBody, and summary to landConversationWork', async () => {
    const { project, taskId, workspace } = await seedConversation('chat to land')
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-${seq}`, enabled: true })
    tasks.startRun({
      taskId,
      workerId: worker.id,
      sessionId: `s-${seq}`,
      projectId: project.id,
      quotaUnverified: false,
      costModelId: null
    })
    commitInWorkspace(workspace, 'feature.txt')

    const spy = vi.spyOn(conversationland, 'landConversationWork').mockResolvedValue({
      ok: true,
      branch: 'warmstart/t-next',
      worktree: workspace,
      commit: 'abc1234'
    } as never)

    const agent = api.apiAgent({} as never)
    const result = await agent['agent.land']({
      sessionId: `s-${seq}`,
      prTitle: 'Public feature',
      prBody: 'Safe description',
      summary: 'Landed feature cleanly'
    })

    expect(result.ok).toBe(true)
    expect(spy).toHaveBeenCalledWith(
      taskId,
      expect.objectContaining({
        sessionId: `s-${seq}`,
        prTitle: 'Public feature',
        prBody: 'Safe description',
        summary: 'Landed feature cleanly'
      })
    )
    spy.mockRestore()
  })
})

/**
 * The reset a build that used to write levels onto conversations left behind.
 *
 * ⛔ **A deliberate decision, not a tidy-up.** Before this change the Commit and Land buttons wrote
 * the chosen level onto `finish_policy`, which is precisely what took the task out of
 * `isOpenConversation`. Landing writes no level now, so a row still carrying one is a record of a
 * mechanism that no longer exists — and left alone it would hold a conversation the operator is
 * still talking in under the one-shot **work** contract, told to commit and report complete on every
 * turn. So the migration puts every `conversation` back on `inherit`.
 *
 * ⚠️ Run by rewinding `user_version` and reopening, which is the shipped SQL rather than a copy of
 * it — and which re-runs every migration after it, so this doubles as the replay-safety check.
 */
describe('migration 64, on a conversation an old build left carrying a level', () => {
  it('puts it back on inherit, so the thread is an open conversation again', async () => {
    const { taskId } = await seedConversation('committed by the old build')
    db.db().prepare("update tasks set finish_policy = 'commit-and-merge' where id = ?").run(taskId)
    expect(isOpenConversation(tasks.requireTask(taskId))).toBe(false)

    const dbPath = join(dir, 'convoland.db')
    db.db().exec(`pragma user_version = ${db.versionBefore("where kind = 'conversation'")}`)
    db.closeDb()
    db.openDb(dbPath)

    const after = tasks.requireTask(taskId)
    expect(after.finishPolicy).toBe('inherit')
    expect(isOpenConversation(after)).toBe(true)
    // ⚠️ And it is scoped: nothing else has ever had its level written by a button.
    const work = tasks.createTask({ title: 'ordinary, set by hand' })
    tasks.updateTask(work.id, { finishPolicy: 'commit-and-push' })
    db.db().exec(`pragma user_version = ${db.versionBefore("where kind = 'conversation'")}`)
    db.closeDb()
    db.openDb(dbPath)
    expect(tasks.requireTask(work.id).finishPolicy).toBe('commit-and-push')
  })
})

/**
 * The trunk tripwire, and the movement a conversation's own landing explains.
 *
 * ⛔ **The same shape as the sibling subtraction, one relationship over.** *Empty branch + target
 * moved* is the signature of an agent that worked in the trunk. A conversation that lands and then
 * answers a question produces exactly that pairing — and it moved the target itself, on purpose,
 * minutes earlier. Without the subtraction every conversation would be handed to a person for
 * review the first time it said something after landing.
 */
describe('the tripwire and a task’s own landings', () => {
  const state = {
    path: 'C:\\ws',
    branch: 'warmstart/t9.2-a-chat',
    dirtyFiles: [],
    untrackedFiles: [],
    unlandedCommits: 0,
    targetBehind: 0,
    landedRef: 'main'
  } as never

  const trunk = {
    before: 'aaaaaaaa',
    after: 'bbbbbbbb',
    commits: ['bbbbbbbb landed by this very conversation']
  }

  const task = { seq: 9, finishAskedAt: null, mandate: { allowed: ['land'] }, finishPolicy: 'inherit' } as never

  it('fires when the movement is explained by nobody', () => {
    expect(
      finish.decideFinish({ task, project: null, state, hasChecks: true, trunk }).kind
    ).toBe('trunk-moved')
  })

  it('⭐ stands down when this task’s own recorded landing accounts for it', () => {
    const decision = finish.decideFinish({
      task,
      project: null,
      state,
      hasChecks: true,
      trunk,
      ownLanded: ['bbbbbbbbcccc']
    })
    expect(decision.kind).not.toBe('trunk-moved')
  })

  it('⛔ still fires on the commits its own landings do not account for', () => {
    const decision = finish.decideFinish({
      task,
      project: null,
      state,
      hasChecks: true,
      trunk: { ...trunk, commits: [...trunk.commits, 'dddddddd somebody worked in the trunk'] },
      ownLanded: ['bbbbbbbbcccc']
    })
    expect(decision.kind).toBe('trunk-moved')
    // ⚠️ And the report names only the unexplained one, so a person is not asked about a commit
    // the tool put there.
    expect(decision.kind === 'trunk-moved' && decision.commits).toEqual([
      'dddddddd somebody worked in the trunk'
    ])
  })
})

/** Where the project's landing target stands, read in the trunk. */
function landingTargetSha(project: Project): string {
  return git(project.root, 'rev-parse', 'main')
}

async function probeJjAvailability(): Promise<{ available: boolean; reason: string; binary: string | null }> {
  const { which, launchArgs, spawnEnv } = await import('./which.js')
  const { compareSemver, JJ_MIN_VERSION, parseJjVersion } = await import('./vcs/jj.js')
  const binary = which('jj')
  if (!binary) return { available: false, reason: 'jj executable not found on PATH', binary: null }
  try {
    const launched = launchArgs(binary, ['--version'])
    const out = execFileSync(launched.command, launched.args, {
      env: spawnEnv(),
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true
    }).trim()
    const parsed = parseJjVersion(out)
    if (!parsed) return { available: false, reason: `unrecognized jj --version output: ${out}`, binary: null }
    if (compareSemver(parsed, JJ_MIN_VERSION) < 0) {
      return { available: false, reason: `jj ${parsed} is below minimum ${JJ_MIN_VERSION}`, binary: null }
    }
    return { available: true, reason: `jj ${parsed} available`, binary }
  } catch (err) {
    return { available: false, reason: `jj failed: ${err instanceof Error ? err.message : String(err)}`, binary: null }
  }
}

const jjProbe = await probeJjAvailability()

describe.skipIf(!jjProbe.available)(`conversation landing on colocated jj (${jjProbe.reason})`, () => {
  it('rotates cleanly to the .2 bookmark after landing', async () => {
    const { launchArgs, spawnEnv } = await import('./which.js')
    const { jjDriver } = await import('./vcs/jj.js')
    const binary = jjProbe.binary!

    const shortDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'cljj-')))
    if (shortDir.length > 88) {
      rmSync(shortDir, { recursive: true, force: true })
      throw new Error(`Temp directory too long for jj 0.46 106-char limit fixture: ${shortDir}`)
    }
    try {
      const root = join(shortDir, 'repo')
      mkdirSync(join(root, '.warmstart'), { recursive: true })
      git(root, 'init', '--initial-branch=main')
      git(root, 'config', 'user.name', 'agentyard test')
      git(root, 'config', 'user.email', 'test@example.invalid')
      writeFileSync(
        join(root, '.warmstart', 'project.json'),
        JSON.stringify({
          schema_version: 1,
          name: 'convo-jj',
          vcs: 'jj',
          workspaces: { poolSize: 1 },
          check: ['node -e "process.exit(0)"'],
          landing: { strategy: 'merge-local', target: 'main' }
        })
      )
      writeFileSync(join(root, 'base.txt'), 'v1\n')
      git(root, 'add', '-A')
      git(root, 'commit', '-m', 'base')

      const runJj = (cwd: string, ...args: string[]): string => {
        const l = launchArgs(binary, ['--no-pager', ...args])
        return execFileSync(l.command, l.args, {
          cwd,
          env: spawnEnv(),
          encoding: 'utf8',
          stdio: ['ignore', 'pipe', 'pipe'],
          windowsHide: true
        }).trim()
      }
      runJj(root, 'git', 'init', '--colocate', root)
      runJj(root, '--ignore-working-copy', '-R', root, 'config', 'set', '--repo', 'revset-aliases."trunk()"', '"main"')

      const project = projects.addProject({ root })
      expect(project.vcs).toBe('jj')

      const [ws] = await worktrees.ensurePool(project)
      expect(ws).toBeTruthy()
      const task = tasks.createTask({
        title: 'jj chat',
        kind: 'conversation',
        projectId: project.id,
        status: 'ready'
      })
      const branch = worktrees.branchNameFor(task.seq, worktrees.branchTitleFor(project, task.title))
      tasks.setTaskBranch(task.id, branch, 1)
      tasks.setStatus(task.id, 'awaiting_human', { branch })
      await worktrees.prepareWorkspace(project, { index: 1, path: ws!, claimId: 'holder-jj' }, branch, task)

      writeFileSync(join(ws!, 'jj-chat.txt'), 'round 1\n')
      runJj(ws!, '-R', ws!, 'describe', '-r', '@', '-m', 'round 1')
      runJj(ws!, '-R', ws!, 'bookmark', 'set', branch, '-r', '@')

      const landed = await conversationland.landConversationWork(task.id)
      expect(landed.ok).toBe(true)
      expect(landed.branch).toBe(branch)
      expect(landed.nextBranch).toMatch(new RegExp(`^warmstart/t${task.seq}\\.2-`))
      expect(tasks.requireTask(task.id).branch).toBe(landed.nextBranch)
      expect(tasks.requireTask(task.id).branchUnit).toBe(2)
      expect(await jjDriver.currentBranch(ws!)).toBe(landed.nextBranch)
      expect(readFileSync(join(root, 'jj-chat.txt'), 'utf8')).toBe('round 1\n')
    } finally {
      try {
        rmSync(shortDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
      } catch {
        // Windows handle cleanup
      }
    }
  }, 60_000)
})
