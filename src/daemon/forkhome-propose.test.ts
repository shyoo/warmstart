import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { createForkHomeHarness, type ForkHomeHarness } from './forkhome.test-helpers.js'

let h: ForkHomeHarness
let projects: ForkHomeHarness['projects']
let tasks: ForkHomeHarness['tasks']
let upstream: ForkHomeHarness['upstream']
let git: ForkHomeHarness['git']
let commitFile: ForkHomeHarness['commitFile']
let seed: ForkHomeHarness['seed']
let fakeGh: ForkHomeHarness['fakeGh']

beforeAll(async () => {
  h = await createForkHomeHarness()
  ;({ projects, tasks, upstream, git, commitFile, seed, fakeGh } = h)
})

afterEach(() => {
  h.resetCaches()
})

afterAll(() => {
  h.teardown()
})

describe('Propose upstream (t903)', () => {
  async function seededTask() {
    const s = seed('home')
    const project = projects.setProjectPolicy(projects.addProject({ root: s.root }).id, {
      upstreamRemote: 'upstream',
      landingTarget: 'main'
    })
    const task = tasks.createTask({ title: 'PRIVATE prompt words', projectId: project.id, createdBy: { kind: 'human' } })
    const branch = `warmstart/t${task.seq}`
    git(s.root, 'checkout', '-q', '-b', branch, 'main')
    const own = commitFile(s.root, 'work.txt', 'the change\n', 'fix: the change upstream wants')
    git(s.root, 'checkout', '-q', 'main')
    tasks.setTaskBranch(task.id, branch, 1)
    return { ...s, project, task, own }
  }

  it('previews only the task’s own commits, onto the upstream, and sends nothing', async () => {
    const { task, own, base } = await seededTask()
    const calls = fakeGh('READ')

    const preview = await upstream.previewUpstreamProposal(task.id)

    expect(preview).toMatchObject({
      upstream: 'Upstream-Org/thing',
      base: 'main',
      baseSha: base,
      branch: `warmstart/up-t${task.seq}`,
      head: `me:warmstart/up-t${task.seq}`,
      title: 'fix: the change upstream wants',
      trust: { trust: 'external', permission: 'READ' }
    })
    // ⛔ The fork-only AGENTS.md commit is on origin/main and is not this task's; it is not offered.
    expect(preview.commits).toEqual([{ sha: own, subject: 'fix: the change upstream wants', files: ['work.txt'], forkOnly: [] }])
    expect(JSON.stringify(preview)).not.toContain('PRIVATE')
    expect(calls.filter((c) => c[0] === 'pr')).toEqual([])
  })

  it('replays exactly those commits onto upstream/main, pushes to the fork and opens the PR there', async () => {
    const { task, forkBare, base } = await seededTask()
    const calls = fakeGh('READ')
    const preview = await upstream.previewUpstreamProposal(task.id)

    const { url } = await upstream.proposeUpstream({
      id: task.id,
      baseSha: preview.baseSha,
      commits: preview.commits.map((c) => c.sha),
      title: 'Fix the change',
      body: 'Why it matters.'
    })

    expect(url).toBe('https://github.com/Upstream-Org/thing/pull/7')
    const pushed = `warmstart/up-t${task.seq}`
    expect(git(forkBare, 'rev-parse', `${pushed}~1`)).toBe(base)
    expect(git(forkBare, 'ls-tree', '--name-only', pushed).split('\n').sort()).toEqual(['README.md', 'work.txt'])
    const create = calls.find((c) => c[0] === 'pr' && c[1] === 'create')!
    const at = (flag: string): string | undefined => create[create.indexOf(flag) + 1]
    expect(at('--repo')).toBe('Upstream-Org/thing')
    expect(at('--head')).toBe(`me:${pushed}`)
    expect(at('--base')).toBe('main')
    expect(at('--title')).toBe('Fix the change')
    const said = tasks.messagesFor(task.id).at(-1)!
    expect(said.text).toBe(`Proposed upstream, on your click: ${url}`)
    // ⛔ Never a landing line: nothing reached this project's own target.
    expect(said.text.startsWith('Landed as')).toBe(false)
    expect(said.text.startsWith('Pull request opened for')).toBe(false)
  })

  it('refuses, sending nothing, when what would be sent is not what the person saw', async () => {
    const { task, forkBare } = await seededTask()
    const calls = fakeGh('READ')
    const preview = await upstream.previewUpstreamProposal(task.id)

    await expect(
      upstream.proposeUpstream({ id: task.id, baseSha: '0'.repeat(40), commits: preview.commits.map((c) => c.sha), title: 't', body: '' })
    ).rejects.toThrow(/changed since you looked/)
    await expect(
      upstream.proposeUpstream({ id: task.id, baseSha: preview.baseSha, commits: [], title: 't', body: '' })
    ).rejects.toThrow(/changed since you looked/)
    expect(calls.filter((c) => c[0] === 'pr')).toEqual([])
    expect(git(forkBare, 'branch', '--list', `warmstart/up-t${task.seq}`)).toBe('')
  })

  it('tells an agent never to push or open a pull request upstream itself', async () => {
    const { upstreamClause } = await import('./prompt.js')
    const home = seed('home')
    const project = projects.setProjectPolicy(projects.addProject({ root: home.root }).id, { upstreamRemote: 'upstream' })
    expect(upstreamClause(project)).toMatch(/Never push to the `upstream` remote or open a pull request on it yourself/)
    const plain = seed('home')
    expect(upstreamClause(projects.addProject({ root: plain.root }))).toBe('')
  })

  it('is not offered on a project whose fork is not home', async () => {
    const { root } = seed('t897')
    const project = projects.addProject({ root })
    const task = tasks.createTask({ title: 'x', projectId: project.id, createdBy: { kind: 'human' } })
    await expect(upstream.previewUpstreamProposal(task.id)).rejects.toThrow(/Make my fork home/)
  })
})

describe('fork-only paths stay in the fork (t907)', () => {
  it('leaves them out of a proposal, file by file, and drops a commit that carries nothing else', async () => {
    const s = seed('home')
    const project = projects.setProjectPolicy(projects.addProject({ root: s.root }).id, {
      upstreamRemote: 'upstream',
      landingTarget: 'main',
      forkOnly: ['AGENTS.md', 'fork/**']
    })
    const task = tasks.createTask({ title: 'x', projectId: project.id, createdBy: { kind: 'human' } })
    const branch = `warmstart/t${task.seq}`
    git(s.root, 'checkout', '-q', '-b', branch, 'main')
    // ⭐ The commit that did not apply before: it edits an AGENTS.md the upstream never had
    // (`modify/delete`) beside the change the upstream wants.
    mkdirSync(join(s.root, 'fork'), { recursive: true })
    writeFileSync(join(s.root, 'AGENTS.md'), 'my own notes, updated\n')
    writeFileSync(join(s.root, 'fork', 'plan.md'), 'the plan\n')
    const mixed = commitFile(s.root, 'work.txt', 'the change\n', 'feat: the change, and my notes')
    const notesOnly = commitFile(s.root, join('fork', 'plan.md'), 'the plan, revised\n', 'fork: revise the plan')
    git(s.root, 'checkout', '-q', 'main')
    tasks.setTaskBranch(task.id, branch, 1)
    fakeGh('READ')

    const preview = await upstream.previewUpstreamProposal(task.id)
    expect(preview.commits.map((c) => c.sha)).toEqual([mixed, notesOnly])
    expect(preview.commits[0]!.forkOnly.sort()).toEqual(['AGENTS.md', 'fork/plan.md'])
    expect(preview.commits[1]!.forkOnly).toEqual(['fork/plan.md'])

    await upstream.proposeUpstream({ id: task.id, baseSha: preview.baseSha, commits: preview.commits.map((c) => c.sha), title: 't', body: '' })

    const pushed = `warmstart/up-t${task.seq}`
    expect(git(s.forkBare, 'ls-tree', '-r', '--name-only', pushed).split('\n').sort()).toEqual(['README.md', 'work.txt'])
    expect(git(s.forkBare, 'rev-list', '--count', `${s.base}..${pushed}`)).toBe('1')
    expect(git(s.forkBare, 'log', '-1', '--format=%s', pushed)).toBe('feat: the change, and my notes')
    expect(tasks.messagesFor(task.id).at(-1)!.detail).toContain("Left out as this fork's own: ")
  })

  it('refuses a proposal with nothing in it but the fork’s own files, and sends nothing', async () => {
    const s = seed('home')
    const project = projects.setProjectPolicy(projects.addProject({ root: s.root }).id, {
      upstreamRemote: 'upstream',
      landingTarget: 'main',
      forkOnly: ['HANDOFF.md']
    })
    const task = tasks.createTask({ title: 'x', projectId: project.id, createdBy: { kind: 'human' } })
    const branch = `warmstart/t${task.seq}`
    git(s.root, 'checkout', '-q', '-b', branch, 'main')
    commitFile(s.root, 'HANDOFF.md', 'state\n', 'docs: handoff')
    git(s.root, 'checkout', '-q', 'main')
    tasks.setTaskBranch(task.id, branch, 1)
    const calls = fakeGh('READ')

    await expect(upstream.previewUpstreamProposal(task.id)).rejects.toThrow(/nothing to propose upstream/)
    expect(calls.filter((c) => c[0] === 'pr')).toEqual([])
  })

  it('keeps only paths inside the repository, as git spells them, and tells the agent which they are', async () => {
    const { upstreamClause } = await import('./prompt.js')
    const s = seed('home')
    const id = projects.addProject({ root: s.root }).id
    const backslash = String.fromCharCode(92)
    expect(() => projects.setProjectPolicy(id, { forkOnly: ['AGENTS.md', '../outside'] })).toThrow(/not a path inside the repository: \.\.\/outside/)
    expect(() => projects.setProjectPolicy(id, { forkOnly: [':(top)x'] })).toThrow(/not a path inside/)
    const project = projects.setProjectPolicy(id, { upstreamRemote: 'upstream', forkOnly: [' AGENTS.md ', `fork${backslash}**`, 'AGENTS.md', ''] })
    expect(project.config.landing?.forkOnly).toEqual(['AGENTS.md', 'fork/**'])
    expect(upstreamClause(project)).toContain('left out of what goes: `AGENTS.md`, `fork/**`')
    expect(projects.setProjectPolicy(id, { forkOnly: null }).config.landing?.forkOnly).toBeUndefined()
  })
})

