import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'
import { isOpenConversation } from '@shared/tasks.js'
import { createConversationLandHarness, type ConversationLandHarness } from './conversationland.test-helpers.js'

let h: ConversationLandHarness
let dir: string
let db: ConversationLandHarness['db']
let projects: ConversationLandHarness['projects']
let tasks: ConversationLandHarness['tasks']
let worktrees: ConversationLandHarness['worktrees']
let conversationland: ConversationLandHarness['conversationland']
let finish: ConversationLandHarness['finish']
let api: ConversationLandHarness['api']
let workers: ConversationLandHarness['workers']
let git: ConversationLandHarness['git']
let seedConversation: ConversationLandHarness['seedConversation']
let commitInWorkspace: ConversationLandHarness['commitInWorkspace']
const seq = 0

beforeAll(async () => {
  h = await createConversationLandHarness()
  ;({ dir, db, projects, tasks, worktrees, conversationland, finish, api, workers, git, seedConversation, commitInWorkspace } = h)
})

afterAll(() => {
  h.teardown()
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
          check: [process.platform === 'win32' ? 'exit 0' : 'true'],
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
