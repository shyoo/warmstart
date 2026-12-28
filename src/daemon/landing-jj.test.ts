import { existsSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import { jjDriver } from './vcs/jj.js'
import { probeJjHost } from './vcs/jj.test-helpers.js'
import { createJjLandingHarness, type JjLandingHarness } from './landing-jj.test-helpers.js'

let h: JjLandingHarness
let jjDir: string
let jjExec: JjLandingHarness['jjExec']
let makeJjProject: JjLandingHarness['makeJjProject']
let tasks: JjLandingHarness['tasks']
let landing: JjLandingHarness['landing']
let git: JjLandingHarness['git']

const jjHost = probeJjHost()

describe.skipIf(!jjHost.available)(`colocated jj landing (${jjHost.reason})`, () => {
  beforeAll(async () => {
    h = await createJjLandingHarness()
    ;({ jjDir, jjExec, makeJjProject, tasks, landing, git } = h)
  })
  beforeEach(() => {
    landing.clearCheckCache()
  })
  afterAll(() => {
    h.teardownJj()
  })
  it('holds empty task bookmark via empty-commit guard and retires it cleanly on Human Complete', async () => {
    const { project, root } = makeJjProject()
    const ws = join(jjDir, `w${h.currentJjSeq()}-empty`)
    await jjDriver.addWorkspace(project, ws, 'main')
    const branch = 'warmstart/t1-jj-empty'
    await jjDriver.switchBranch(ws, branch, 'main')
    const task = tasks.createTask({ title: 'jj empty', projectId: project.id, createdBy: { kind: 'human' } })

    const res = await landing.landTask({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(res.ok).toBe(false)
    expect(res.noCommits).toBe(true)

    expect(await landing.retireEmptyBranch(project, branch, 'main')).toBe(true)
    expect(await jjDriver.branchExists(project, branch)).toBe(false)
    expect(existsSync(join(root, '.jj'))).toBe(true)
  }, 60_000)

  it('lands described @ work via merge-local onto detached trunk, and holds when trunk is dirty', async () => {
    const { project, root } = makeJjProject()
    const ws = join(jjDir, `w${h.currentJjSeq()}-ml`)
    await jjDriver.addWorkspace(project, ws, 'main')
    const branch = 'warmstart/t2-jj-merge-local'
    await jjDriver.switchBranch(ws, branch, 'main')
    const task = tasks.createTask({ title: 'jj merge-local', projectId: project.id, createdBy: { kind: 'human' } })

    writeFileSync(join(ws, 'Change.txt'), 'jj merge-local body\n')
    jjExec(ws, 'describe', '-m', 'feat: Change.txt')

    // Dirty trunk @ blocks with trunkBusy: true before moving anything.
    writeFileSync(join(root, 'trunk-wip.txt'), 'dirty\n')
    const busy = await landing.landTask({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(busy.ok).toBe(false)
    expect(busy.trunkBusy).toBe(true)
    expect(busy.reason).toContain('trunk-wip.txt')

    rmSync(join(root, 'trunk-wip.txt'))
    jjExec(root, 'status')

    // Clean trunk (with colocated detached HEAD + empty @ over main) fast-forwards and retires branch.
    const landed = await landing.landTask({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(landed.ok, landed.reason).toBe(true)
    expect(landed.strategy).toBe('merge-local')
    expect(landed.pushed).toBe(false)
    expect(landed.branchDeleted).toBe(true)
    expect(readFileSync(join(root, 'Change.txt'), 'utf8')).toBe('jj merge-local body\n')
    expect(await jjDriver.branchExists(project, branch)).toBe(false)
  }, 60_000)

  it('pushes to origin via auto-land', async () => {
    const { project, bareRemote } = makeJjProject({ withRemote: true })
    const ws1 = join(jjDir, `w${h.currentJjSeq()}-auto`)
    await jjDriver.addWorkspace(project, ws1, 'main')
    const branch = 'warmstart/t3-jj-auto'
    await jjDriver.switchBranch(ws1, branch, 'main')
    const task = tasks.createTask({ title: 'jj auto-land', projectId: project.id, createdBy: { kind: 'human' } })

    writeFileSync(join(ws1, 'Remote.txt'), 'auto-landed\n')
    jjExec(ws1, 'describe', '-m', 'feat: Remote.txt')

    const landed = await landing.landTask({
      project,
      task,
      workspacePath: ws1,
      branch,
      policy: 'commit-and-push'
    })
    expect(landed.ok, landed.reason).toBe(true)
    expect(landed.strategy).toBe('auto-land')
    expect(landed.pushed).toBe(true)
    expect(landed.branchDeleted).toBe(true)
    expect(git(bareRemote!, 'rev-parse', 'refs/heads/main')).toBe(landed.commit)
  }, 60_000)

})
