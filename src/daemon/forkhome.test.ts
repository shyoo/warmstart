import { mkdirSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { createForkHomeHarness, FORK_URL, UP_URL, type ForkHomeHarness } from './forkhome.test-helpers.js'

let h: ForkHomeHarness
let dir: string
let projects: ForkHomeHarness['projects']
let setup: ForkHomeHarness['setup']
let upstream: ForkHomeHarness['upstream']
let repotrust: ForkHomeHarness['repotrust']
let spawn: ForkHomeHarness['spawn']
let git: ForkHomeHarness['git']
let url: ForkHomeHarness['url']
let commitFile: ForkHomeHarness['commitFile']
let seed: ForkHomeHarness['seed']
let fakeGh: ForkHomeHarness['fakeGh']
let seq = 0

/** One more commit on the upstream itself, as its maintainers would push it. */
function upstreamCommit(upBare: string, name: string, content: string, message: string): string {
  seq += 1
  const work = join(dir, `upwork${seq}`)
  git(dir, 'clone', '-q', upBare, work)
  git(work, 'config', 'user.email', 'maintainer@example.invalid')
  git(work, 'config', 'user.name', 'Maintainer')
  const sha = commitFile(work, name, content, message)
  git(work, 'push', '-q', 'origin', 'HEAD:main')
  return sha
}

beforeAll(async () => {
  h = await createForkHomeHarness()
  ;({ dir, projects, setup, upstream, repotrust, spawn, git, url, commitFile, seed, fakeGh } = h)
})

afterEach(() => {
  h.resetCaches()
})

afterAll(() => {
  h.teardown()
})

describe('whose repository it is (t903)', () => {
  it('counts ADMIN and MAINTAIN as yours and nothing else', () => {
    expect(repotrust.trustFor('ADMIN')).toBe('own')
    expect(repotrust.trustFor('maintain')).toBe('own')
    // ⛔ The operator's answer: a collaborator with WRITE on somebody else's project is still external.
    expect(repotrust.trustFor('WRITE')).toBe('external')
    expect(repotrust.trustFor('READ')).toBe('external')
    expect(repotrust.trustFor('')).toBe('unknown')
    expect(repotrust.trustFor(null)).toBe('unknown')
  })

  it('reads it from gh, and calls a remote off github.com unknown without asking', async () => {
    const calls = fakeGh('READ')
    const reading = await repotrust.repoTrust('Upstream-Org/thing')
    expect(reading).toMatchObject({ slug: 'Upstream-Org/thing', trust: 'external', permission: 'READ' })
    expect(calls[0]).toEqual(['repo', 'view', 'Upstream-Org/thing', '--json', 'viewerPermission', '--jq', '.viewerPermission'])

    const local = join(dir, 'offgithub')
    mkdirSync(local)
    git(local, 'init', '-q')
    git(local, 'remote', 'add', 'origin', join(dir, 'nowhere.git'))
    const off = await repotrust.remoteTrust(local, 'origin')
    expect(off.trust).toBe('unknown')
    expect(off.reason).toMatch(/not on github\.com/)
    expect(calls).toHaveLength(1)
  })
})

describe('Make my fork home (t903)', () => {
  it('swaps the remotes, re-points the trunk at the fork, and turns a pull-request finish into a push', async () => {
    const { root } = seed('t897')
    const project = projects.addProject({ root })
    projects.setProjectPolicy(project.id, { pushRemote: 'fork', finish: 'pull-request', landingTarget: 'main' })

    const result = await setup.makeForkHome(project.id)

    expect(url(root, 'origin')).toBe(FORK_URL)
    expect(url(root, 'upstream')).toBe(UP_URL)
    expect(git(root, 'remote').split('\n').sort()).toEqual(['origin', 'upstream'])
    // ⛔ The trunk tracked the upstream; left that way a bare `git push` would go to their repository.
    expect(git(root, 'rev-parse', '--abbrev-ref', 'main@{upstream}')).toBe('origin/main')
    expect(result).toMatchObject({ fork: 'me/thing', upstream: 'Upstream-Org/thing', warnings: [] })
    expect(result.project.config.landing?.upstreamRemote).toBe('upstream')
    expect(result.project.config.landing?.pushRemote).toBeUndefined()
    expect(result.project.config.landing?.finish).toBe('commit-and-push')
    expect(projects.policyFor(result.project).upstreamRemote).toBe('upstream')

    await expect(setup.makeForkHome(project.id)).rejects.toThrow(/already home/)
  })

  it('refuses before renaming anything when an upstream remote already exists', async () => {
    const { root } = seed('t897')
    git(root, 'remote', 'add', 'upstream', 'https://github.com/someone/else.git')
    await expect(setup.swapToForkHome(root, 'fork', 'main')).rejects.toThrow(/already has an `upstream` remote/)
    expect(url(root, 'origin')).toBe(UP_URL)
    expect(url(root, 'fork')).toBe(FORK_URL)
  })

  /**
   * ⛔ The wizard's whole path: clone, `gh repo fork`, then the fork made home — so a project born
   * from the checkbox never has the t897 layout that sent t902's pull request upstream.
   *
   * ⚠️ `gh repo fork` is faked by doing what it does to the clone (adding the remote); the clone,
   * the renames and the fetch are real, through `GIT_CONFIG_*` so the clone itself is rewritten.
   */
  it('clones, forks, and makes the fork home in one step', async () => {
    const { upBare, forkBare } = seed('home')
    const saved = { ...process.env }
    Object.assign(process.env, {
      GIT_CONFIG_COUNT: '2',
      GIT_CONFIG_KEY_0: `url.${upBare}.insteadOf`,
      GIT_CONFIG_VALUE_0: UP_URL,
      GIT_CONFIG_KEY_1: `url.${forkBare}.insteadOf`,
      GIT_CONFIG_VALUE_1: FORK_URL
    })
    const realRun = spawn.run
    vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, args: unknown, opts: unknown, ...rest: unknown[]) => {
      if (typeof cmd === 'string' && /gh(\.exe)?$/i.test(cmd)) {
        const a = args as string[]
        if (a[0] === 'repo' && a[1] === 'fork') git((opts as { cwd: string }).cwd, 'remote', 'add', a[4]!, FORK_URL)
        return { stdout: '', stderr: '' }
      }
      return (realRun as (...x: unknown[]) => unknown)(cmd, args, opts, ...rest)
    }) as never)
    try {
      seq += 1
      const root = join(dir, `wizard${seq}`)
      const result = await setup.cloneProject({ source: 'Upstream-Org/thing', root, fork: true })

      expect(result).toMatchObject({ upstreamRemote: 'upstream', fork: 'me/thing', upstream: 'Upstream-Org/thing', defaultBranch: 'main' })
      expect(result.warnings).toEqual([])
      expect(url(root, 'origin')).toBe(FORK_URL)
      expect(url(root, 'upstream')).toBe(UP_URL)
      expect(git(root, 'rev-parse', '--abbrev-ref', 'main@{upstream}')).toBe('origin/main')
    } finally {
      for (const key of Object.keys(process.env)) if (!(key in saved)) delete process.env[key]
      Object.assign(process.env, saved)
    }
  })

  it('keeps the finish policy the operator chose when it was not pull-request', async () => {
    const { root } = seed('t897')
    const project = projects.addProject({ root })
    projects.setProjectPolicy(project.id, { pushRemote: 'fork', finish: 'commit-and-verify' })
    const result = await setup.makeForkHome(project.id)
    expect(result.project.config.landing?.finish).toBe('commit-and-verify')
  })
})

describe('Sync from upstream (t907)', () => {
  function home(finish: 'commit-and-merge' | 'commit-and-push') {
    const s = seed('home')
    const project = projects.setProjectPolicy(projects.addProject({ root: s.root }).id, {
      upstreamRemote: 'upstream',
      landingTarget: 'main',
      finish
    })
    return { ...s, project }
  }

  it('merges the upstream’s new commits under the fork’s own, never rewriting them, and does not push unless the policy does', async () => {
    const s = home('commit-and-merge')
    const theirs = upstreamCommit(s.upBare, 'NEWS.md', 'news\n', 'upstream: news')

    const result = await upstream.syncFromUpstream(s.project.id)

    expect(result).toMatchObject({ from: 'upstream/main', into: 'main', incoming: 1, fastForward: false, pushed: false })
    expect(git(s.root, 'rev-parse', 'HEAD')).toBe(result.head)
    // ⛔ A merge: both parents kept, the fork's own AGENTS.md commit still where it was published.
    expect(git(s.root, 'rev-list', '--parents', '-n', '1', 'HEAD').split(' ').slice(1)).toEqual([s.forkOnly, theirs])
    expect(git(s.forkBare, 'rev-parse', 'main')).toBe(s.forkOnly)
    // And a second press has nothing to do.
    expect((await upstream.syncFromUpstream(s.project.id)).incoming).toBe(0)
  })

  it('pushes to the fork when the finish policy pushes', async () => {
    const s = home('commit-and-push')
    upstreamCommit(s.upBare, 'NEWS.md', 'news\n', 'upstream: news')
    fakeGh('ADMIN')

    const result = await upstream.syncFromUpstream(s.project.id)

    expect(result.pushed).toBe(true)
    expect(git(s.forkBare, 'rev-parse', 'main')).toBe(result.head)
  })

  it('aborts a conflict, names the files and leaves the checkout as it was', async () => {
    const s = home('commit-and-merge')
    commitFile(s.root, 'README.md', 'ours\n', 'fork: our readme')
    const before = git(s.root, 'rev-parse', 'HEAD')
    upstreamCommit(s.upBare, 'README.md', 'theirs\n', 'upstream: their readme')

    await expect(upstream.syncFromUpstream(s.project.id)).rejects.toThrow(/conflicts in README\.md\. The merge was aborted/)
    expect(git(s.root, 'rev-parse', 'HEAD')).toBe(before)
    expect(git(s.root, 'status', '--porcelain')).toBe('')
  })

  it('refuses while the checkout is behind its own fork, or on another branch', async () => {
    const s = home('commit-and-merge')
    upstreamCommit(s.upBare, 'NEWS.md', 'news\n', 'upstream: news')
    seq += 1
    const elsewhere = join(dir, `forkwork${seq}`)
    git(dir, 'clone', '-q', s.forkBare, elsewhere)
    git(elsewhere, 'config', 'user.email', 'me@example.invalid')
    git(elsewhere, 'config', 'user.name', 'Me')
    commitFile(elsewhere, 'MINE.md', 'from my laptop\n', 'fork: from another machine')
    git(elsewhere, 'push', '-q', 'origin', 'HEAD:main')
    const before = git(s.root, 'rev-parse', 'HEAD')

    await expect(upstream.syncFromUpstream(s.project.id)).rejects.toThrow(/1 commit behind `origin\/main`/)
    git(s.root, 'checkout', '-q', '-b', 'side')
    await expect(upstream.syncFromUpstream(s.project.id)).rejects.toThrow(/checked out rather than `main`/)
    expect(git(s.root, 'rev-parse', 'main')).toBe(before)
  })
})
