import { cpSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

let h: LandingHarness
let dir: string
let projects: LandingHarness['projects']
let tasks: LandingHarness['tasks']
let landing: LandingHarness['landing']
let commits: LandingHarness['commits']
let deliveries: LandingHarness['deliveries']
let events: LandingHarness['events']
let repotrust: LandingHarness['repotrust']
let git: LandingHarness['git']
let makeRepo: LandingHarness['makeRepo']
let seq = 0

beforeAll(async () => {
  h = await createLandingHarness()
  ;({ dir, projects, tasks, landing, commits, deliveries, events, repotrust, git, makeRepo } = h)
})

beforeEach(() => {
  landing.clearCheckCache()
})

afterAll(() => {
  h.teardown()
})


describe('pull-request landing strategy', () => {
  let undoGh: () => void
  beforeAll(async () => {
    const { stubCliPath } = await import('./testkit.js')
    undoGh = stubCliPath('gh')
  })
  afterAll(() => {
    undoGh()
  })
  afterEach(() => {
    vi.restoreAllMocks()
  })
  // ⚠️ These fixtures' origins are local bare repositories, which `gh` cannot read a permission
  // for; each test says whose repository it is standing in for. Mine, unless it says otherwise.
  beforeEach(() => {
    vi.spyOn(repotrust, 'remoteTrust').mockResolvedValue({
      slug: 'me/thing',
      trust: 'own',
      permission: 'ADMIN',
      readAt: Date.now()
    })
  })

  function isGhCall(cmd: unknown, args: unknown): boolean {
    if (cmd === 'git') return false
    if (typeof cmd === 'string' && /gh(\.exe)?$/i.test(cmd)) return true
    if (Array.isArray(args) && args.includes('pr')) return true
    return false
  }

  let prRemoteTemplate: { root: string; remote: string } | null = null
  function ensurePrRemoteTemplate(): { root: string; remote: string } {
    if (prRemoteTemplate) return prRemoteTemplate
    const root = makeRepo('_tpl-pr-root')
    const remote = join(dir, '_tpl-pr-remote.git')
    git(dir, 'init', '--template=', '--bare', '--initial-branch=main', remote)
    git(root, 'remote', 'add', 'origin', remote)
    git(root, 'push', '-u', 'origin', 'main')
    prRemoteTemplate = { root, remote }
    return prRemoteTemplate
  }

  function seedRepoWithRemote(branch: string) {
    const tpl = ensurePrRemoteTemplate()
    seq += 1
    const root = join(dir, `pr-root${seq}`)
    const remote = join(dir, `pr-remote${seq}.git`)
    cpSync(tpl.remote, remote, { recursive: true })
    cpSync(tpl.root, root, { recursive: true })
    const cfgPath = join(root, '.git', 'config')
    const tplFwd = tpl.remote.replaceAll('\\', '/')
    const tplBack = tpl.remote.replaceAll('/', '\\')
    const tplEsc = tplBack.replaceAll('\\', '\\\\')
    const dstFwd = remote.replaceAll('\\', '/')
    const cfg = readFileSync(cfgPath, 'utf8')
      .replaceAll(tplEsc, dstFwd)
      .replaceAll(tplFwd, dstFwd)
      .replaceAll(tplBack, dstFwd)
    writeFileSync(cfgPath, cfg)

    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `pr task ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    const ws = join(dir, `pr-ws${seq}`)
    git(root, 'worktree', 'add', '-b', branch, ws, 'main')
    writeFileSync(join(ws, 'file.txt'), 'pr work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'work on pr')
    return { project, task, root, ws, branch }
  }

  it('opens a pull request when gh pr create succeeds', async () => {
    const branch = 'warmstart/t372-open-pr'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        return {
          stdout: 'https://github.com/shyoo/awardtracker/pull/138\n',
          stderr: ''
        }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(true)
    expect(result.strategy).toBe('pull-request')
    expect(result.pushed).toBe(true)
    expect(result.prUrl).toBe('https://github.com/shyoo/awardtracker/pull/138')
    expect(result.branch).toBe(branch)
    expect(deliveries.deliveriesForTask(task.id)).toMatchObject([
      { url: result.prUrl, branch, headSha: result.commit, state: 'open' }
    ])
  })

  /**
   * ⛔ t897: a contribution's origin is somebody else's repository. The branch has to go to the
   * fork, and the PR has to be opened *on origin's repository* from `<fork owner>:<branch>` — a bare
   * `--head <branch>` names a branch on the base repository, which does not exist there.
   *
   * ⚠️ Both remotes read as github.com (that is where the slugs come from) while the push is
   * rewritten to a local bare repository by `pushInsteadOf`, so nothing here touches a network.
   */
  it('pushes to the fork and opens the pull request on origin from the fork owner', async () => {
    const branch = 'warmstart/t897'
    const { project, task, root, ws } = seedRepoWithRemote(branch)
    const forkBare = join(dir, `pr-fork${seq}.git`)
    git(dir, 'init', '--bare', forkBare)
    git(root, 'remote', 'set-url', 'origin', 'https://github.com/Upstream-Org/thing.git')
    git(root, 'remote', 'add', 'fork', 'https://github.com/me/thing.git')
    git(root, 'config', `url.${forkBare}.pushInsteadOf`, 'https://github.com/me/thing.git')
    const forked = projects.setProjectPolicy(project.id, { pushRemote: 'fork' })

    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    let ghArgs: string[] = []
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        ghArgs = rest[0] as string[]
        return { stdout: 'https://github.com/Upstream-Org/thing/pull/9\n', stderr: '' }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    expect(await landing.pullRequest.canLand({ project: forked, task, workspacePath: ws, branch, policy: 'pull-request' }))
      .toEqual({ ok: true })
    const result = await landing.pullRequest.land({ project: forked, task, workspacePath: ws, branch, policy: 'pull-request' })

    expect(result.ok).toBe(true)
    expect(result.pushRemote).toBe('fork')
    expect(git(forkBare, 'rev-parse', branch)).toBe(result.commit)
    const at = (flag: string): string | undefined => ghArgs[ghArgs.indexOf(flag) + 1]
    expect(at('--repo')).toBe('Upstream-Org/thing')
    expect(at('--head')).toBe(`me:${branch}`)
    expect(at('--base')).toBe('main')
    expect(landing.landedMessage(result, 'main', null).detail).toContain('Pushed to `fork/warmstart/t897`.')
  })

  /**
   * ⛔ t903: t902 opened PR #116 on `Optiscaler-Client/Optiscaler-Client`, a repository its operator
   * does not maintain, because its finish policy said `pull-request` and nothing knew whose it was.
   */
  it('never opens a pull request on a repository you do not maintain, and never calls gh pr create', async () => {
    const branch = 'warmstart/t903-external'
    const { project, task, ws } = seedRepoWithRemote(branch)
    vi.spyOn(repotrust, 'remoteTrust').mockResolvedValue({
      slug: 'Upstream-Org/thing',
      trust: 'external',
      permission: 'READ',
      readAt: Date.now()
    })
    const spawn = await import('./spawn.js')
    const ghCalls: unknown[] = []
    const realRun = spawn.run
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        ghCalls.push(rest[0])
        return { stdout: 'https://github.com/Upstream-Org/thing/pull/1\n', stderr: '' }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)
    const ctx = { project, task, workspacePath: ws, branch, policy: 'pull-request' as const }

    const verdict = await landing.pullRequest.canLand(ctx)
    expect(verdict.ok).toBe(false)
    expect(verdict.reason).toMatch(/maintained by somebody else — your permission there is READ/)
    expect(verdict.reason).toMatch(/Propose upstream/)
    // ⛔ And the strategy itself refuses, whoever calls it without asking first.
    const result = await landing.pullRequest.land(ctx)
    expect(result.ok).toBe(false)
    expect(ghCalls).toEqual([])
    expect(deliveries.deliveriesForTask(task.id)).toEqual([])
  })

  it('treats a repository whose owner cannot be read as somebody else’s for a pull request', async () => {
    const branch = 'warmstart/t903-unknown'
    const { project, task, ws } = seedRepoWithRemote(branch)
    vi.spyOn(repotrust, 'remoteTrust').mockResolvedValue({
      slug: null,
      trust: 'unknown',
      permission: null,
      readAt: Date.now(),
      reason: 'gh is not signed in'
    })
    const verdict = await landing.pullRequest.canLand({ project, task, workspacePath: ws, branch, policy: 'pull-request' })
    expect(verdict.ok).toBe(false)
    expect(verdict.reason).toMatch(/could not tell whose/)
  })

  it('refuses to push the trunk to a repository GitHub says is not yours, and still pushes one it cannot read', async () => {
    const branch = 'warmstart/t903-push'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const ctx = { project, task, workspacePath: ws, branch, policy: 'commit-and-push' as const }
    vi.spyOn(repotrust, 'remoteTrust').mockResolvedValue({
      slug: 'Upstream-Org/thing',
      trust: 'external',
      permission: 'WRITE',
      readAt: Date.now()
    })
    const refused = await landing.autoLand.canLand(ctx)
    expect(refused.ok).toBe(false)
    expect(refused.reason).toMatch(/never pushes to a repository you do not maintain/)

    // ⚠️ Not on github.com, or no gh: what commit-and-push has always done, and git refuses a push
    // the account may not make by itself.
    vi.spyOn(repotrust, 'remoteTrust').mockResolvedValue({
      slug: null,
      trust: 'unknown',
      permission: null,
      readAt: Date.now(),
      reason: 'not on github.com'
    })
    expect(await landing.autoLand.canLand(ctx)).toEqual({ ok: true })
  })

  it('refuses a fork project whose push remote is missing, naming how to add it', async () => {
    const branch = 'warmstart/t898'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const forked = projects.setProjectPolicy(project.id, { pushRemote: 'fork' })
    const verdict = await landing.pullRequest.canLand({ project: forked, task, workspacePath: ws, branch, policy: 'pull-request' })
    expect(verdict.ok).toBe(false)
    expect(verdict.reason).toMatch(/no remote by that name/)
  })

  it('uses explicit prTitle and prBody without leaking raw task.title', async () => {
    const branch = 'warmstart/t847-explicit-pr'
    const { project, task, ws } = seedRepoWithRemote(branch)
    tasks.updateTask(task.id, { title: 'PRIVATE: secret token 12345 in prompt' })
    const currentTask = tasks.requireTask(task.id)

    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    let capturedArgs: string[] = []
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        capturedArgs = rest[0] as string[]
        return {
          stdout: 'https://github.com/shyoo/awardtracker/pull/847\n',
          stderr: ''
        }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task: currentTask,
      workspacePath: ws,
      branch,
      policy: 'pull-request',
      prTitle: 'Public feature title',
      prBody: 'Public description of changes'
    })

    expect(result.ok).toBe(true)
    const titleIdx = capturedArgs.indexOf('--title')
    const bodyIdx = capturedArgs.indexOf('--body')
    expect(titleIdx).toBeGreaterThanOrEqual(0)
    expect(bodyIdx).toBeGreaterThanOrEqual(0)
    const passedTitle = capturedArgs[titleIdx + 1]
    const passedBody = capturedArgs[bodyIdx + 1]

    expect(passedTitle).toBe(`t${currentTask.seq}: Public feature title`)
    expect(passedBody).toContain('Public description of changes')
    expect(passedTitle).not.toContain('PRIVATE')
    expect(passedBody).not.toContain('PRIVATE')
  })

  it('uses controller summarization when explicit prTitle is omitted', async () => {
    const branch = 'warmstart/t847-controller-pr'
    const { project, task, ws } = seedRepoWithRemote(branch)
    tasks.updateTask(task.id, { title: 'PRIVATE: secret token 12345 in prompt' })
    const currentTask = tasks.requireTask(task.id)

    const controller = await import('./controller.js')
    const summarySpy = vi.spyOn(controller, 'requestPullRequestSummary').mockResolvedValue({
      title: 'feat: add public feature safely',
      body: 'Detailed technical summary of changes.'
    })

    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    let capturedArgs: string[] = []
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        capturedArgs = rest[0] as string[]
        return {
          stdout: 'https://github.com/shyoo/awardtracker/pull/848\n',
          stderr: ''
        }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task: currentTask,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(true)
    expect(summarySpy).toHaveBeenCalled()
    const titleIdx = capturedArgs.indexOf('--title')
    const bodyIdx = capturedArgs.indexOf('--body')
    const passedTitle = capturedArgs[titleIdx + 1]
    const passedBody = capturedArgs[bodyIdx + 1]

    expect(passedTitle).toBe(`t${currentTask.seq}: feat: add public feature safely`)
    expect(passedBody).toContain('Detailed technical summary of changes.')
    expect(passedTitle).not.toContain('PRIVATE')
    expect(passedBody).not.toContain('PRIVATE')
  })

  it('falls back to titleSummary or commit subject and NEVER raw task.title when controller is unavailable', async () => {
    const branch = 'warmstart/t847-fallback-pr'
    const { project, task, ws } = seedRepoWithRemote(branch)
    tasks.updateTask(task.id, {
      title: 'PRIVATE: secret token 12345 in prompt',
      titleSummary: 'Sanitized AI headline'
    })
    const currentTask = tasks.requireTask(task.id)

    const controller = await import('./controller.js')
    vi.spyOn(controller, 'requestPullRequestSummary').mockResolvedValue(null)

    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    let capturedArgs: string[] = []
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        capturedArgs = rest[0] as string[]
        return {
          stdout: 'https://github.com/shyoo/awardtracker/pull/849\n',
          stderr: ''
        }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task: currentTask,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(true)
    const titleIdx = capturedArgs.indexOf('--title')
    const bodyIdx = capturedArgs.indexOf('--body')
    const passedTitle = capturedArgs[titleIdx + 1]
    const passedBody = capturedArgs[bodyIdx + 1]

    expect(passedTitle).toBe(`t${currentTask.seq}: Sanitized AI headline`)
    expect(passedTitle).not.toContain('PRIVATE')
    expect(passedBody).not.toContain('PRIVATE')
  })

  it('detects existing pull request on gh pr create failure and succeeds with prUrl', async () => {
    const branch = 'warmstart/t372-existing-pr'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    const existingError = new Error(
      'Command failed: gh.EXE pr create ... a pull request for branch "warmstart/t372-existing-pr" into branch "main" already exists:\nhttps://github.com/shyoo/awardtracker/pull/138\n'
    )
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        throw existingError
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(true)
    expect(result.strategy).toBe('pull-request')
    expect(result.pushed).toBe(true)
    expect(result.prUrl).toBe('https://github.com/shyoo/awardtracker/pull/138')
    expect(result.branch).toBe(branch)
  })

  it('falls back to gh pr view when error says already exists without embedded URL', async () => {
    const branch = 'warmstart/t372-view-fallback'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    let ghCalls = 0
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        ghCalls++
        if (ghCalls === 1) {
          throw new Error('a pull request for branch already exists')
        }
        return { stdout: 'https://github.com/shyoo/awardtracker/pull/139\n', stderr: '' }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(true)
    expect(result.strategy).toBe('pull-request')
    expect(result.prUrl).toBe('https://github.com/shyoo/awardtracker/pull/139')
  })

  it('returns ok: false when gh pr create fails with an unrelated error', async () => {
    const branch = 'warmstart/t372-err'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        throw new Error('network connection timed out')
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const result = await landing.pullRequest.land({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'pull-request'
    })

    expect(result.ok).toBe(false)
    expect(result.strategy).toBe('pull-request')
    expect(result.reason).toContain('network connection timed out')
    expect(result.reason).toContain('may already be pushed')
  })

  it('force-with-lease retries a rejected push when a later run rewrote history already on the open PR', async () => {
    // ⛔ Regression for the cascade in t509: the closing contract every run gets only forbids
    // rewriting commits already on the *landing target*, not commits already pushed as this task's
    // own open pull request - so a later run legitimately squashes what it finds there. A plain
    // `git push` cannot land that, and used to be reported as an ordinary failure ("may already be
    // pushed") that repeated on every retry with nothing to act on.
    const branch = 'warmstart/t509-rewrite'
    const { project, task, ws } = seedRepoWithRemote(branch)
    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    const ghSucceeds = vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) return { stdout: 'https://github.com/shyoo/awardtracker/pull/509\n', stderr: '' }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const first = await landing.pullRequest.land({ project, task, workspacePath: ws, branch, policy: 'pull-request' })
    expect(first.ok).toBe(true)
    ghSucceeds.mockRestore()

    // A later run adds a second commit, then squashes the pair - legitimate under the closing
    // contract because neither commit is on the landing target yet, only on this task's own branch.
    writeFileSync(join(ws, 'file2.txt'), 'more pr work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'more work on pr')
    git(ws, 'reset', '--soft', 'HEAD~2')
    git(ws, 'commit', '-m', 'squashed pr work')
    const rewrittenHead = git(ws, 'rev-parse', 'HEAD')

    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        throw new Error(
          `Command failed: gh.EXE pr create ... a pull request for branch "${branch}" into branch ` +
            '"main" already exists:\nhttps://github.com/shyoo/awardtracker/pull/509\n'
        )
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const second = await landing.pullRequest.land({ project, task, workspacePath: ws, branch, policy: 'pull-request' })

    expect(second.ok).toBe(true)
    expect(second.commit).toBe(rewrittenHead)
    expect(second.prUrl).toBe('https://github.com/shyoo/awardtracker/pull/509')
    // Proves the remote branch actually carries the rewritten history, not just that the call
    // returned `ok` - a plain push silently doing nothing would still hit the "already exists" path.
    expect(git(ws, 'rev-parse', `origin/${branch}`)).toBe(rewrittenHead)
    expect(deliveries.deliveriesForTask(task.id).at(-1)).toMatchObject({ headSha: rewrittenHead, state: 'open' })
  })

  it('reconciles a squash merge and retires only the unchanged, unheld branch', async () => {
    const branch = 'warmstart/t375-squash-merged'
    const { task, root, ws } = seedRepoWithRemote(branch)
    const headSha = git(ws, 'rev-parse', 'HEAD')
    const url = 'https://github.com/shyoo/awardtracker/pull/375'
    tasks.setTaskBranch(task.id, branch, 1)
    tasks.addMessage(
      task.id,
      'system',
      `Pull request opened for \`${headSha.slice(0, 8)}\` into \`main\`: ${url}`
    )

    git(root, 'worktree', 'remove', ws)
    git(root, 'merge', '--squash', branch)
    git(root, 'commit', '-m', 'squash merged task')
    const mergeSha = git(root, 'rev-parse', 'HEAD')
    git(root, 'push', 'origin', 'main')

    const spawn = await import('./spawn.js')
    const realRun = spawn.run
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, ...rest: unknown[]) => {
      if (isGhCall(cmd, rest[0])) {
        return {
          stdout: JSON.stringify({
            state: 'MERGED',
            baseRefName: 'main',
            headRefName: branch,
            headRefOid: headSha,
            mergedAt: new Date().toISOString(),
            mergeCommit: { oid: mergeSha }
          }),
          stderr: ''
        }
      }
      return (realRun as (...args: unknown[]) => unknown)(cmd, ...rest)
    }) as never)

    const heard: import('@shared/protocol.js').DaemonEvent[] = []
    events.setEventSink((e) => heard.push(e))
    try {
      await deliveries.reconcilePullRequestDeliveries()

      expect(git(root, 'branch', '--list', branch)).toBe('')
      const [delivery] = deliveries.deliveriesForTask(task.id)
      expect(delivery).toMatchObject({ state: 'merged', mergeSha, headSha })
      expect(typeof delivery?.reconciledAt).toBe('number')
      expect(commits.taskCommits(task.id)).toMatchObject([
        { sha: mergeSha, target: 'main', source: 'pull-request' }
      ])
      expect(heard.some((e) => e.type === 'project.changed' && e.project.id === task.projectId)).toBe(true)
      expect(heard.some((e) => e.type === 'task.changed' && e.task.id === task.id)).toBe(true)
    } finally {
      events.setEventSink(() => {})
    }
  })
})

/**
 * The trunk read that stopped t446 and t447 (2026-09-14): *"the trunk could not be read: … fatal:
 * Invalid path '/mnt': No such file or directory"*. A bridged agent's test run had written
 * `core.worktree = /mnt/c/…/ws3` into the trunk's config — see `repairTrunkConfig` in worktrees.ts —
 * and both tasks went to `awaiting_human` with their work intact on the branch and nothing landed.
 * The landing now repairs the config before it asks, so the same trunk answers *ready*.
 */
