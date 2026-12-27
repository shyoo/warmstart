import { execFileSync } from 'node:child_process'
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { jjDriver } from './vcs/jj.js'
import { probeJjHost } from './vcs/jj.test-helpers.js'
import { launchArgs, spawnEnv, which } from './which.js'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

let h: LandingHarness
let projects: LandingHarness['projects']
let tasks: LandingHarness['tasks']
let landing: LandingHarness['landing']
let git: LandingHarness['git']

beforeAll(async () => {
  h = await createLandingHarness()
  ;({ projects, tasks, landing, git } = h)
})

beforeEach(() => {
  landing.clearCheckCache()
})

afterAll(() => {
  h.teardown()
})


const jjHost = probeJjHost()

describe.skipIf(!jjHost.available)(`colocated jj landing (${jjHost.reason})`, () => {
  let jjDir: string

  const jjExec = (cwd: string, ...args: string[]): string => {
    const binary = which('jj')
    if (!binary) throw new Error('jj binary unavailable')
    const launched = launchArgs(binary, ['--no-pager', ...args])
    return execFileSync(launched.command, launched.args, {
      cwd,
      env: spawnEnv(),
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true
    }).trim()
  }

  beforeAll(() => {
    jjDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'jjl-')))
    if (jjDir.length > 88) {
      throw new Error(`Temp directory too long for jj 0.46 106-char limit test fixture: ${jjDir}`)
    }
  })

  afterAll(() => {
    try {
      rmSync(jjDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Best-effort cleanup on Windows handles.
    }
  })

  let jjSeq = 0
  const jjTemplates = new Map<string, string>()
  function baseGitTemplate(withRemote: boolean): string {
    const key = withRemote ? 'remote' : 'local'
    const existing = jjTemplates.get(key)
    if (existing) return existing
    const tpl = join(jjDir, `_tpl-${key}`)
    mkdirSync(join(tpl, '.warmstart'), { recursive: true })
    git(tpl, 'init', '--template=', '--initial-branch=main')
    git(tpl, 'config', 'user.name', 'agentyard test')
    git(tpl, 'config', 'user.email', 'test@example.invalid')
    git(tpl, 'config', 'gc.auto', '0')
    writeFileSync(
      join(tpl, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: `jj-${key}-fixture`,
        vcs: 'jj',
        check: [],
        landing: { strategy: withRemote ? 'auto-land' : 'merge-local', target: 'main' }
      })
    )
    writeFileSync(join(tpl, 'README.md'), '# jj fixture\n')
    git(tpl, 'add', '-A')
    git(tpl, 'commit', '-m', 'initial')
    jjTemplates.set(key, tpl)
    return tpl
  }

  function makeJjProject(opts?: { withRemote?: boolean }): {
    project: Project
    root: string
    bareRemote?: string
  } {
    jjSeq += 1
    const name = `j${jjSeq}`
    const root = join(jjDir, name)
    cpSync(baseGitTemplate(Boolean(opts?.withRemote)), root, { recursive: true })

    let bareRemote: string | undefined
    if (opts?.withRemote) {
      bareRemote = join(jjDir, `b${jjSeq}.git`)
      mkdirSync(bareRemote, { recursive: true })
      git(bareRemote, 'init', '--template=', '--bare', '--initial-branch=main')
      git(root, 'remote', 'add', 'origin', bareRemote)
      git(root, 'push', '-u', 'origin', 'main')
    }

    jjExec(root, 'git', 'init', '--colocate', root)
    jjExec(root, 'config', 'set', '--repo', 'user.name', 'agentyard test')
    jjExec(root, 'config', 'set', '--repo', 'user.email', 'test@example.invalid')
    // Leave trunk @ as an empty undescribed child of main, matching colocated jj defaults.
    jjExec(root, 'new', 'main')

    const project = projects.addProject({ root })
    return { project: { ...project, vcs: 'jj' }, root, bareRemote }
  }

  it('holds empty task bookmark via empty-commit guard and retires it cleanly on Human Complete', async () => {
    const { project, root } = makeJjProject()
    const ws = join(jjDir, `w${jjSeq}-empty`)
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
    const ws = join(jjDir, `w${jjSeq}-ml`)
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
    const ws1 = join(jjDir, `w${jjSeq}-auto`)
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

  it('fast-forwards planner branches via merge-branch', async () => {
    const { project, root } = makeJjProject()
    const planBranch = 'warmstart/plan-jj'
    await jjDriver.createBranch(project, planBranch, 'main')
    const wsChild = join(jjDir, `w${jjSeq}-child`)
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
    const ws = join(jjDir, `w${jjSeq}-conflict`)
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
    const ws = join(jjDir, `w${jjSeq}-res`)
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

