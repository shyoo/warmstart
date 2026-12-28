import { writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { Project } from '@shared/tasks.js'
import { messageBody } from './threadline.js'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

let h: LandingHarness
let dir: string
let projects: LandingHarness['projects']
let tasks: LandingHarness['tasks']
let landing: LandingHarness['landing']
let resources: LandingHarness['resources']
let landingQueue: LandingHarness['landingQueue']
let queueDefaults: LandingHarness['queueDefaults']
let git: LandingHarness['git']
let makeRepo: LandingHarness['makeRepo']
let seq = 0

beforeAll(async () => {
  h = await createLandingHarness()
  ;({ dir, projects, tasks, landing, resources, landingQueue, queueDefaults, git, makeRepo } = h)
})

beforeEach(() => {
  landing.clearCheckCache()
})

afterAll(() => {
  h.teardown()
})

interface Race {
  project: Project
  aTask: string
  bTask: string
  aPath: string
  bPath: string
  root: string
}

/** One project, two worktrees, each holding a branch with a real commit. The t26/t27 shape. */
function seedRace(a: string, b: string): Race {
  seq += 1
  const root = makeRepo(`race${seq}`)
  const project = projects.addProject({ root })
  // ⚠️ The trunk is detached on purpose. `auto-land` on a project with no remote fast-forwards the
  // target by fetching into it, and git refuses to fetch into a branch that is checked out.
  git(root, 'switch', '--detach', 'main')

  const make = (branch: string, dirName: string): { taskId: string; path: string } => {
    const path = join(dir, dirName)
    git(root, 'worktree', 'add', '-b', branch, path, 'main')
    writeFileSync(join(path, `${dirName}.txt`), `work from ${branch}\n`)
    git(path, 'add', '-A')
    git(path, 'commit', '-m', `real work on ${branch}`)
    const task = tasks.createTask({
      title: `race ${branch}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    return { taskId: task.id, path }
  }

  const one = make(a, `race${seq}-a`)
  const two = make(b, `race${seq}-b`)
  return { project, aTask: one.taskId, bTask: two.taskId, aPath: one.path, bPath: two.path, root }
}

/** Hold the project's landing lock under some other name, the way a task mid-landing does. */
function holdTheLock(project: Project, holder: string): { release: () => void } {
  resources.upsertResource({
    id: resources.landResourceId(project.id),
    projectId: project.id,
    kind: 'exclusive',
    label: `${project.name} landing`,
    capacity: 1
  })
  const held = resources.claim(resources.landResourceId(project.id), holder)
  if (!held) throw new Error('the fixture could not take the landing lock')
  return { release: () => resources.release(held.id) }
}

const said = (taskId: string): string => tasks.messagesFor(taskId).map(messageBody).join('\n')

/**
 * Block until the task has actually queued, rather than for a number of milliseconds.
 *
 * ⛔ A fixture that released the lock after a fixed delay was racing the *preamble* — `landTask`
 * spends a few hundred milliseconds on `git status` and `rev-list` before it ever asks for the lock,
 * so a 60ms hold was released before the contention it was supposed to create. Three of these tests
 * passed against a build with no queue in it at all. Waiting for the message the queue itself posts
 * is the only signal that does not depend on how fast git is today.
 */
async function waitUntilQueued(taskId: string): Promise<void> {
  const deadline = Date.now() + 5000
  while (Date.now() < deadline && !said(taskId).includes('Waiting to land')) {
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
}


describe('landing lock queueing and empty-check paths', () => {
  afterEach(() => Object.assign(landingQueue, queueDefaults))

  it('waits for a lock that is busy now and free in a moment, then lands', async () => {
    const race = seedRace('warmstart/t44-a', 'warmstart/t44-b')
    landingQueue.pollMs = 10
    landingQueue.waitMs = 10_000
    const lock = holdTheLock(race.project, 'a-task-that-is-landing')

    const pending = landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t44-a'
    })
    await waitUntilQueued(race.aTask)
    lock.release()
    const result = await pending

    expect(result.ok, result.reason).toBe(true)
    expect(git(race.root, 'rev-list', '--count', `main..${result.commit}`)).toBe('0')
    expect(said(race.aTask)).toContain('Waiting to land')
    expect(said(race.aTask)).toContain('Landed as')
  })

  it('releases the lock afterwards, so the queue drains rather than stopping', async () => {
    // ⛔ One leaked exclusive claim stalls a project forever, and the symptom is silence.
    const race = seedRace('warmstart/t45-a', 'warmstart/t45-b')
    landingQueue.pollMs = 10
    const lock = holdTheLock(race.project, 'a-task-that-is-landing')

    const pending = landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t45-a'
    })
    await waitUntilQueued(race.aTask)
    lock.release()

    // ⛔ And it landed. A lock nobody ever took is also free, so the count alone proves nothing.
    expect((await pending).ok).toBe(true)
    expect(resources.availability(resources.landResourceId(race.project.id))?.free).toBe(1)
  })

  it('gives up on a lock that never frees, and says the branch is fine', async () => {
    // ⚠️ Bounded. An unbounded wait inside a completion is a deadlock with a patient face — the task
    //    would hold its workspace and its session for as long as the daemon lived.
    const race = seedRace('warmstart/t46-a', 'warmstart/t46-b')
    landingQueue.pollMs = 10
    landingQueue.waitMs = 120
    holdTheLock(race.project, 'a-task-that-never-finishes')

    const result = await landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t46-a'
    })

    expect(result.ok).toBe(false)
    expect(tasks.getTask(race.aTask)?.status).toBe('awaiting_human')
    // ⭐ The message the operator acts on. A queue that ran out is a retry, not an investigation, and
    //    the branch is intact either way.
    expect(said(race.aTask)).toContain('Nothing is wrong with the branch')
    expect(git(race.aPath, 'rev-parse', '--verify', 'warmstart/t46-a')).toBeTruthy()
  })

  // ⚠️ `toBeLessThan(5_000)` enforces the cancel timing against the thirty-second queue budget;
  //    inherit the 60s suite timeout so Windows `seedRace` git setup under parallel load cannot trip a stale 10s cap.
  it('stops waiting when the task is cancelled underneath it', async () => {
    const race = seedRace('warmstart/t47-a', 'warmstart/t47-b')
    landingQueue.pollMs = 10
    landingQueue.waitMs = 30_000
    holdTheLock(race.project, 'a-task-that-never-finishes')

    const started = Date.now()
    const pending = landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t47-a'
    })
    setTimeout(() => tasks.setStatus(race.aTask, 'cancelling'), 50)
    const result = await pending

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('cancelled')
    // ⛔ It stopped because of the cancel, not because it out-waited a thirty-second budget.
    expect(Date.now() - started).toBeLessThan(5_000)
  })

  it('lands anyway when the holder is not a task this fleet has', async () => {
    // ⚠️ The *wait* is what serialises the two; the edge only records that it happened. A holder with
    //    no task row — a hand-taken claim, a row since deleted — costs the record and nothing else.
    const race = seedRace('warmstart/t48-a', 'warmstart/t48-b')
    landingQueue.pollMs = 10
    landingQueue.waitMs = 10_000
    const lock = holdTheLock(race.project, 'not-a-task-id')

    const pending = landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t48-a'
    })
    await waitUntilQueued(race.aTask)
    lock.release()
    const result = await pending

    expect(result.ok, result.reason).toBe(true)
    expect(tasks.requireTask(race.aTask).dependsOn).toHaveLength(0)
  })

  it('refuses to close a cycle, and lands both regardless', async () => {
    const race = seedRace('warmstart/t49-a', 'warmstart/t49-b')
    landingQueue.pollMs = 20
    // Whichever of these ends up queueing, the edge it wants may already run the other way.
    tasks.addDependency(race.aTask, race.bTask)

    const [a, b] = await Promise.all([
      landing.landTask({
        project: race.project,
        task: tasks.requireTask(race.aTask),
        workspacePath: race.aPath,
        branch: 'warmstart/t49-a'
      }),
      landing.landTask({
        project: race.project,
        task: tasks.requireTask(race.bTask),
        workspacePath: race.bPath,
        branch: 'warmstart/t49-b'
      })
    ])

    expect(a.ok, a.reason).toBe(true)
    expect(b.ok, b.reason).toBe(true)
    expect(tasks.requireTask(race.bTask).dependsOn).not.toContain(race.aTask)
  })

  it('adds nothing and says nothing when there is no queue', async () => {
    // ⛔ The guard, and it must keep passing when the queue is deleted. A landing that never
    //    contended must not acquire a dependency it did not need, and must not claim it waited.
    const race = seedRace('warmstart/t50-a', 'warmstart/t50-b')

    const result = await landing.landTask({
      project: race.project,
      task: tasks.requireTask(race.aTask),
      workspacePath: race.aPath,
      branch: 'warmstart/t50-a'
    })

    expect(result.ok, result.reason).toBe(true)
    expect(result.contendedWith).toBeUndefined()
    expect(tasks.requireTask(race.aTask).dependsOn).toHaveLength(0)
    expect(said(race.aTask)).not.toContain('Waiting to land')
  })

  it('lands onto local main when no check commands are configured, marking the thread unverified (t1481)', async () => {
    seq += 1
    const repo = makeRepo(`no-checks-land-${seq}`)
    const project = projects.addProject({ root: repo, name: `no-checks-land-${seq}` })
    const task = tasks.createTask({ title: 'Early docs commit', projectId: project.id, finishPolicy: 'commit-and-merge' })
    const ws = join(dir, `ws-no-checks-${seq}`)
    const branch = `warmstart/t${task.seq}-docs`
    git(repo, 'worktree', 'add', '-b', branch, ws, 'main')
    writeFileSync(join(ws, 'PLAN.md'), '# Early stage plan\n')
    git(ws, 'add', 'PLAN.md')
    git(ws, 'commit', '-q', '-m', 'Add architecture plan before code exists')

    const result = await landing.landTask({
      project,
      task,
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })

    expect(result.ok, result.reason).toBe(true)
    expect(result.checksPassed).toBe(0)
    expect(git(repo, 'show', 'main:PLAN.md').trim()).toBe('# Early stage plan')
    expect(said(task.id)).toContain('Nothing was verified')
    expect(said(task.id)).toContain('declares no check commands')
    expect(said(task.id)).not.toContain('Verified first')
  })

  it('does not claim verification when post-check merge fails on a project with no checks (t1481)', async () => {
    seq += 1
    const repo = makeRepo(`no-checks-merge-fail-${seq}`)
    const project = projects.addProject({ root: repo, name: `no-checks-merge-fail-${seq}` })
    const planner = tasks.createTask({ title: 'Planner', projectId: project.id, kind: 'plan' })
    const planBranch = `warmstart/t${planner.seq}-planner`
    const planWs = join(dir, `ws-plan-hold-${seq}`)
    git(repo, 'worktree', 'add', '-b', planBranch, planWs, 'main')
    const child = tasks.createTask({
      title: 'Child without checks',
      projectId: project.id,
      parentTaskId: planner.id,
      landingTarget: planBranch
    })
    const ws = join(dir, `ws-child-no-checks-${seq}`)
    const childBranch = `warmstart/t${child.seq}-child`
    git(repo, 'worktree', 'add', '-b', childBranch, ws, planBranch)
    writeFileSync(join(ws, 'DOC.md'), 'doc\n')
    git(ws, 'add', 'DOC.md')
    git(ws, 'commit', '-q', '-m', 'Add DOC')

    // Because `planBranch` is still checked out in `planWs`, merge-branch refuses after checks (skipped).
    const result = await landing.landTask({
      project,
      task: child,
      workspacePath: ws,
      branch: childBranch,
      policy: 'commit-and-merge'
    })

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('(nothing verified)')
    expect(result.reason).not.toContain('committed and verified')
  })
})

/**
 * The sentence itself, without a repository behind it.
 *
 * ⛔ **Each clause is written only when the fact behind it is known**, and that is the property
 * worth pinning: a strategy that does not verify must say nothing about verification rather than
 * leave the reader to assume it happened, and a count of zero checks is the *opposite* of verified
 * rather than a smaller amount of it.
 */
