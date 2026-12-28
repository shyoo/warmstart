import { writeFileSync } from 'node:fs'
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
  it('fast-forwards planner branches via merge-branch', async () => {
    const { project, root } = makeJjProject()
    const planBranch = 'warmstart/plan-jj'
    await jjDriver.createBranch(project, planBranch, 'main')
    const wsChild = join(jjDir, `w${h.currentJjSeq()}-child`)
    await jjDriver.addWorkspace(project, wsChild, 'main')
    const childBranch = 'warmstart/t4-jj-child'
    await jjDriver.switchBranch(wsChild, childBranch, planBranch)
    writeFileSync(join(wsChild, 'Child.txt'), 'piece\n')
    jjExec(wsChild, 'describe', '-m', 'feat: child')
    const childTask = tasks.createTask({
      title: 'jj child',
      projectId: project.id,
      createdBy: { kind: 'human' },
      landingTarget: planBranch
    })

    const childRes = await landing.landTask({
      project,
      task: childTask,
      workspacePath: wsChild,
      branch: childBranch,
      policy: 'commit-and-merge'
    })
    expect(childRes.ok, childRes.reason).toBe(true)
    expect(childRes.strategy).toBe('merge-branch')
    expect(git(root, 'rev-parse', planBranch)).toBe(childRes.commit)
    expect(await jjDriver.branchExists(project, childBranch)).toBe(false)
  }, 60_000)

  it('refuses stored conflicts before rebase and reverts conflicting rebases cleanly', async () => {
    const { project, root } = makeJjProject()
    const ws = join(jjDir, `w${h.currentJjSeq()}-conflict`)
    await jjDriver.addWorkspace(project, ws, 'main')
    const branch = 'warmstart/t5-jj-conflict'
    await jjDriver.switchBranch(ws, branch, 'main')
    const task = tasks.createTask({ title: 'jj conflict', projectId: project.id, createdBy: { kind: 'human' } })

    writeFileSync(join(ws, 'README.md'), '# branch edit\n')
    jjExec(ws, 'describe', '-m', 'branch edit README')

    writeFileSync(join(root, 'README.md'), '# trunk edit\n')
    jjExec(root, 'describe', '-m', 'trunk edit README')
    jjExec(root, 'bookmark', 'set', 'main', '-r', '@')
    jjExec(root, 'new', 'main')

    const failed = await landing.landTask({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(failed.ok).toBe(false)
    expect(failed.reason).toMatch(/conflict/i)
    // op revert restored ws clean without leaving stored conflicts behind.
    expect(await jjDriver.hasConflicts(ws, branch)).toBe(false)

    // Re-describe before forcing a stored conflict so jj creates a distinct commit hash even within the same second.
    jjExec(ws, 'describe', '-r', branch, '-m', 'branch edit README (stored conflict)')
    jjExec(ws, 'rebase', '-b', branch, '-d', 'main')
    expect(await jjDriver.hasConflicts(ws, branch)).toBe(true)
    const refused = await landing.landTask({
      project,
      task: tasks.requireTask(task.id),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })
    expect(refused.ok).toBe(false)
    expect(refused.reason).toContain('unresolved stored conflicts')
    expect(refused.reason).toContain('README.md')
  }, 60_000)

  it('starts stored-conflict resolution by rebasing and cleanly reverts on abortRebase', async () => {
    const { project, root } = makeJjProject()
    const ws = join(jjDir, `w${h.currentJjSeq()}-res`)
    await jjDriver.addWorkspace(project, ws, 'main')
    const branch = 'warmstart/t6-jj-resolve'
    await jjDriver.switchBranch(ws, branch, 'main')

    writeFileSync(join(ws, 'README.md'), '# branch side\n')
    jjExec(ws, 'describe', '-m', 'branch edit README')

    writeFileSync(join(root, 'README.md'), '# trunk side\n')
    jjExec(root, 'describe', '-m', 'trunk edit README')
    jjExec(root, 'bookmark', 'set', 'main', '-r', '@')
    jjExec(root, 'new', 'main')

    expect(await jjDriver.hasConflicts(ws, branch)).toBe(false)
    const begun = await landing.beginConflictResolution(ws, 'main', project, branch)
    expect(begun).toEqual({ resolved: false, paths: ['README.md'] })
    expect(await jjDriver.hasConflicts(ws, branch)).toBe(true)

    await landing.abortRebase(ws, project)
    expect(await jjDriver.hasConflicts(ws, branch)).toBe(false)
  }, 60_000)
})
