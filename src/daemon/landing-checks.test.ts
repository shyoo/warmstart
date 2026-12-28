import { existsSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { FinishPolicy, Project } from '@shared/tasks.js'
import { messageBody } from './threadline.js'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

let h: LandingHarness
let dir: string
let projects: LandingHarness['projects']
let tasks: LandingHarness['tasks']
let landing: LandingHarness['landing']
let events: LandingHarness['events']
let git: LandingHarness['git']
let makeRepo: LandingHarness['makeRepo']
let seedTask: LandingHarness['seedTask']
let seq = 0

function seedLocal(branch: string): { project: Project; taskId: string; root: string; ws: string } {
  seq += 1
  const root = makeRepo(`local${seq}`)
  const project = projects.addProject({ root })
  const task = tasks.createTask({
    title: `local ${seq}`,
    projectId: project.id,
    createdBy: { kind: 'human' }
  })
  const ws = join(dir, `local${seq}-ws`)
  git(root, 'worktree', 'add', '-b', branch, ws, 'main')
  writeFileSync(join(ws, 'work.txt'), 'agent work\n')
  git(ws, 'add', '-A')
  git(ws, 'commit', '-m', 'the agent did the work')
  return { project, taskId: task.id, root, ws }
}

const land = async (
  project: Project,
  taskId: string,
  ws: string,
  branch: string,
  policy: FinishPolicy
) =>
  landing.landTask({
    project,
    task: tasks.requireTask(taskId),
    workspacePath: ws,
    branch,
    policy
  })

beforeAll(async () => {
  h = await createLandingHarness()
  ;({ dir, projects, tasks, landing, events, git, makeRepo } = h)
  seedTask = (branch: string) => {
    seq += 1
    const root = makeRepo(`repo${seq}`)
    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `landing ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    git(root, 'switch', '-c', branch)
    return { project, taskId: task.id, root }
  }
})

beforeEach(() => {
  landing.clearCheckCache()
})

afterAll(() => {
  h.teardown()
})

describe('landing checks, queue, cache, and stages', () => {
  it('⛔ counts only the commits the target does not have when a landing fails (t697)', async () => {
    // t691, 2026-09-25: a branch one commit ahead of `main` was reported as "4 commit(s)", because
    // `main`'s own unpushed commits counted as the task's — and it read as a stale workspace.
    const branch = 'warmstart/t87-count'
    const { project, taskId, root, ws } = seedLocal(branch)
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({ schema_version: 1, name: 'count', vcs: 'git', check: ['git nope-this-is-not-a-command'], landing: { target: 'main' } })
    )
    // Committed, so the trunk is clean — and `main` gains a commit the branch was not cut from.
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'the operator declared a check')
    const reloaded = projects.reloadProject(project.id) ?? project
    expect(Number(git(ws, 'rev-list', '--count', branch))).toBeGreaterThan(1)

    const result = await land(reloaded, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(false)
    const said = tasks.messagesFor(taskId).map((m) => m.detail ?? '').join('\n')
    expect(said).toContain(`1 commit(s) are on \`${branch}\``)
  })

  it('⛔ runs one landing’s checks at a time, even across projects (t697)', async () => {
    // t691's checks ran beside another project's suite and timed out; the same branch passed alone.
    const trace = join(dir, 't697-checks.log').replace(/\\/g, '/')
    const step = "const f=require('fs'),p=process.argv[1];f.appendFileSync(p,'s\\n');setTimeout(()=>f.appendFileSync(p,'e\\n'),400)"
    const seeded = ['warmstart/t88-one', 'warmstart/t89-two'].map((branch) => {
      const s = seedLocal(branch)
      writeFileSync(
        join(s.root, '.warmstart', 'project.json'),
        JSON.stringify({ schema_version: 1, name: branch, vcs: 'git', check: [`node -e "${step}" "${trace}"`], landing: { target: 'main' } })
      )
      return { ...s, branch, project: projects.reloadProject(s.project.id) ?? s.project }
    })

    const results = await Promise.all(seeded.map((s) => land(s.project, s.taskId, s.ws, s.branch, 'commit-and-verify')))

    expect(results.map((r) => r.ok)).toEqual([true, true])
    expect(readFileSync(trace, 'utf8').split('\n').filter(Boolean)).toEqual(['s', 'e', 's', 'e'])
  })

  it('emits live queued_checks progress with active holder details and advances after first completes', async () => {
    const startedFile = join(dir, 'queued-progress.started')
    const releaseFile = join(dir, 'queued-progress.release')
    const holderScript = join(dir, 'queued-holder.cjs')
    writeFileSync(
      holderScript,
      `const fs = require('node:fs');\n` +
        `const release = process.argv[2];\n` +
        `const started = process.argv[3];\n` +
        `fs.writeFileSync(started, 'ready\\n');\n` +
        `const deadline = setTimeout(() => process.exit(1), 15000);\n` +
        `const timer = setInterval(() => { if (fs.existsSync(release)) { clearInterval(timer); clearTimeout(deadline); process.exit(0); } }, 25);\n`
    )
    const firstSeed = seedLocal('warmstart/t188-holder')
    const secondSeed = seedLocal('warmstart/t189-waiter')
    writeFileSync(
      join(firstSeed.root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'holder-proj',
        vcs: 'git',
        check: [`"${process.execPath}" "${holderScript}" "${releaseFile}" "${startedFile}"`],
        landing: { target: 'main' }
      })
    )
    writeFileSync(
      join(secondSeed.root, '.warmstart', 'project.json'),
      JSON.stringify({ schema_version: 1, name: 'waiter-proj', vcs: 'git', check: [process.platform === 'win32' ? 'exit 0' : 'true'], landing: { target: 'main' } })
    )
    const firstProject = projects.reloadProject(firstSeed.project.id) ?? firstSeed.project
    const secondProject = projects.reloadProject(secondSeed.project.id) ?? secondSeed.project

    const seen: Array<{ taskId: string; phase?: string; queuedBehind?: number; activeProject?: string; activeCommand?: string }> = []
    let releaseSent = false
    events.setEventSink((ev) => {
      if (ev.type === 'task.changed' && ev.task.landing && ev.task.landingProgress) {
        const entry = {
          taskId: ev.task.id,
          phase: ev.task.landingProgress.phase,
          queuedBehind: ev.task.landingProgress.queuedBehind,
          activeProject: ev.task.landingProgress.activeProject,
          activeCommand: ev.task.landingProgress.activeCommand
        }
        seen.push(entry)
        if (!releaseSent && entry.taskId === secondSeed.taskId && entry.phase === 'queued_checks' && entry.activeCommand) {
          releaseSent = true
          writeFileSync(releaseFile, 'go\n')
        }
      }
    })
    try {
      const firstPromise = land(firstProject, firstSeed.taskId, firstSeed.ws, 'warmstart/t188-holder', 'commit-and-verify')
      // Wait until the holder is actually executing its check so the waiter deterministically queues behind it.
      const startDeadline = Date.now() + 10_000
      while (!existsSync(startedFile) && Date.now() < startDeadline) {
        await new Promise((r) => setTimeout(r, 25))
      }
      expect(existsSync(startedFile)).toBe(true)
      const secondPromise = land(secondProject, secondSeed.taskId, secondSeed.ws, 'warmstart/t189-waiter', 'commit-and-verify')
      const results = await Promise.all([firstPromise, secondPromise])
      expect(results.map((r) => r.ok)).toEqual([true, true])
      const queued = seen.find(
        (s) => s.taskId === secondSeed.taskId && s.phase === 'queued_checks' && Boolean(s.activeCommand)
      )
      expect(queued, `seen=${JSON.stringify(seen)}`).toBeDefined()
      expect(queued?.queuedBehind).toBe(1)
      expect(queued?.activeProject).toBe(firstProject.name)
      expect(queued?.activeCommand).toContain('queued-holder.cjs')
      expect(seen.some((s) => s.taskId === secondSeed.taskId && s.phase === 'running_checks')).toBe(true)
    } finally {
      if (!releaseSent) writeFileSync(releaseFile, 'go\n')
      events.setEventSink(() => {})
    }
  })

  it('times out a hanging check, kills its descendant tree, and unblocks the queued landing', async () => {
    const pidFile = join(dir, 'stuck-check-grandchild.pid')
    const scriptFile = join(dir, 'stuck-check.cjs')
    writeFileSync(
      scriptFile,
      `const { spawn } = require('node:child_process');\n` +
        `const fs = require('node:fs');\n` +
        `const c = spawn(process.execPath, ['-e', 'setTimeout(()=>{}, 30000)'], { stdio: 'inherit' });\n` +
        `fs.writeFileSync(process.argv[2], String(c.pid));\n` +
        `setTimeout(()=>{}, 30000);\n`
    )
    const stuckSeed = seedLocal('warmstart/t190-stuck')
    const nextSeed = seedLocal('warmstart/t191-next')
    writeFileSync(
      join(stuckSeed.root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'stuck-proj',
        vcs: 'git',
        check: [`"${process.execPath}" "${scriptFile}" "${pidFile}"`],
        landing: { target: 'main' }
      })
    )
    writeFileSync(
      join(nextSeed.root, '.warmstart', 'project.json'),
      JSON.stringify({ schema_version: 1, name: 'next-proj', vcs: 'git', check: [process.platform === 'win32' ? 'exit 0' : 'true'], landing: { target: 'main' } })
    )
    const stuckProject = projects.reloadProject(stuckSeed.project.id) ?? stuckSeed.project
    const nextProject = projects.reloadProject(nextSeed.project.id) ?? nextSeed.project

    landing.setCheckTimeoutForTests(800)
    try {
      const [stuckRes, nextRes] = await Promise.all([
        land(stuckProject, stuckSeed.taskId, stuckSeed.ws, 'warmstart/t190-stuck', 'commit-and-verify'),
        land(nextProject, nextSeed.taskId, nextSeed.ws, 'warmstart/t191-next', 'commit-and-verify')
      ])
      expect(stuckRes.ok).toBe(false)
      expect(stuckRes.checkOutput).toMatch(/timed out/i)
      expect(nextRes.ok).toBe(true)

      const grandchildPid = Number(readFileSync(pidFile, 'utf8').trim())
      const alive = (): boolean => {
        try {
          process.kill(grandchildPid, 0)
          return true
        } catch (err) {
          return (err as NodeJS.ErrnoException).code === 'EPERM'
        }
      }
      const deadline = Date.now() + 2000
      while (Date.now() < deadline && alive()) {
        await new Promise((r) => setTimeout(r, 50))
      }
      expect(alive()).toBe(false)
    } finally {
      landing.setCheckTimeoutForTests(null)
    }
  })

  it('lets the policy choose the strategy, not the project’s legacy field', () => {
    // ⛔ `makeRepo` writes `landing.strategy: 'auto-land'`. Before 2026-08-30 that field decided
    // what ran, so a project resolved to `pull-request` would still have had its trunk pushed.
    seq += 1
    const project = projects.addProject({ root: makeRepo(`policy${seq}`) })
    expect(landing.strategyFor(project, 'commit-and-merge').id).toBe('merge-local')
    expect(landing.strategyFor(project, 'commit-and-verify').id).toBe('verify-only')
    expect(landing.strategyFor(project, 'pull-request').id).toBe('pull-request')
    expect(landing.strategyFor(project, 'commit-and-push').id).toBe('auto-land')
    // ⚠️ `custom` is the one that still falls through to the project's own field: the tool is
    // tidying up behind an instruction the agent was given.
    expect(landing.strategyFor(project, 'custom').id).toBe('auto-land')
  })

  it('caches passing checks by clean Tree SHA and invalidates on dirty tree, new tree commit, config change, and failures', async () => {
    const branch = 'warmstart/t90-cache'
    const { project, taskId, ws, root } = seedLocal(branch)
    const counter = join(dir, 'cache-count.log').replace(/\\/g, '/')
    const tick = `require('fs').appendFileSync(process.argv[1],'run\\n')`
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'cache',
        vcs: 'git',
        check: [`node -e "${tick}" "${counter}"`],
        landing: { target: 'main' }
      })
    )
    const reloaded = projects.reloadProject(project.id) ?? project

    // First clean run executes command and populates cache.
    const first = await land(reloaded, taskId, ws, branch, 'commit-and-verify')
    expect(first.ok).toBe(true)
    expect(first.checksPassed).toBe(1)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run'])

    // Second run on identical clean Tree SHA skips re-executing the check command.
    const second = await land(reloaded, taskId, ws, branch, 'commit-and-verify')
    expect(second.ok).toBe(true)
    expect(second.checksPassed).toBe(1)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run'])

    // Dirty tree (untracked file permitted by keepsWorkspace) bypasses the clean-tree cache.
    const untracked = join(ws, 'untracked-cache-test.tmp')
    writeFileSync(untracked, 'dirty\n')
    const dirtyRes = await landing.landTask({
      project: reloaded,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-verify',
      keepsWorkspace: true
    })
    expect(dirtyRes.ok).toBe(true)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run', 'run'])
    rmSync(untracked, { force: true })

    // Restoring clean tree hits the original cached Tree-SHA entry again.
    const cleanAgain = await land(reloaded, taskId, ws, branch, 'commit-and-verify')
    expect(cleanAgain.ok).toBe(true)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run', 'run'])

    // Changing env invalidates cache key.
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'cache',
        vcs: 'git',
        check: [`node -e "${tick}" "${counter}"`],
        env: { EXTRA_FLAG: '1' },
        landing: { target: 'main' }
      })
    )
    const envChanged = projects.reloadProject(project.id) ?? project
    const third = await land(envChanged, taskId, ws, branch, 'commit-and-verify')
    expect(third.ok).toBe(true)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run', 'run', 'run'])

    // New commit changing Tree SHA invalidates cache key.
    writeFileSync(join(ws, 'work.txt'), 'updated agent work\n')
    git(ws, 'add', 'work.txt')
    git(ws, 'commit', '-m', 'second commit changes tree')
    const fourth = await land(envChanged, taskId, ws, branch, 'commit-and-verify')
    expect(fourth.ok).toBe(true)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual(['run', 'run', 'run', 'run'])

    // Failing check is never cached.
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'cache-fail',
        vcs: 'git',
        check: [`node -e "${tick};process.exit(1)" "${counter}"`],
        landing: { target: 'main' }
      })
    )
    const failingProj = projects.reloadProject(project.id) ?? project
    const fail1 = await land(failingProj, taskId, ws, branch, 'commit-and-verify')
    const fail2 = await land(failingProj, taskId, ws, branch, 'commit-and-verify')
    expect(fail1.ok).toBe(false)
    expect(fail2.ok).toBe(false)
    expect(readFileSync(counter, 'utf8').split('\n').filter(Boolean)).toEqual([
      'run',
      'run',
      'run',
      'run',
      'run',
      'run'
    ])
  })

  it('runs checkGroups stages concurrently within each stage and halts on first failing stage', async () => {
    const branch = 'warmstart/t91-stages'
    const { project, taskId, ws, root } = seedLocal(branch)
    const trace = join(dir, 'stages-trace.log').replace(/\\/g, '/')
    const aStarted = join(dir, 'stage1-a.started').replace(/\\/g, '/')
    const bStarted = join(dir, 'stage1-b.started').replace(/\\/g, '/')
    const barrier =
      `const f=require('fs'),[t,me,peer,s,e]=process.argv.slice(1);` +
      `f.appendFileSync(t,s+'\\n');f.writeFileSync(me,'1');` +
      `const end=Date.now()+5000;` +
      `const id=setInterval(()=>{if(f.existsSync(peer)){clearInterval(id);f.appendFileSync(t,e+'\\n');}else if(Date.now()>end){clearInterval(id);process.exit(2);}},20)`
    const stage1 = [
      `node -e "${barrier}" "${trace}" "${aStarted}" "${bStarted}" a1 a2`,
      `node -e "${barrier}" "${trace}" "${bStarted}" "${aStarted}" b1 b2`
    ]
    const stage2 = [`node -e "require('fs').appendFileSync(process.argv[1],'stage2\\n')" "${trace}"`]
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'stages-ok',
        vcs: 'git',
        checkGroups: [stage1, stage2],
        landing: { target: 'main' }
      })
    )
    const okProj = projects.reloadProject(project.id) ?? project
    const okRes = await land(okProj, taskId, ws, branch, 'commit-and-verify')
    expect(okRes.ok).toBe(true)
    expect(okRes.checksPassed).toBe(3)
    const lines = readFileSync(trace, 'utf8').split('\n').filter(Boolean)
    expect(lines.length).toBe(5)
    expect(lines.at(-1)).toBe('stage2')
    // Both stage 1 commands started before either finished (concurrent inside stage 1).
    expect(lines.slice(0, 2).sort()).toEqual(['a1', 'b1'])

    // Failing stage 1 prevents stage 2 from running.
    const failTrace = join(dir, 'stages-fail.log').replace(/\\/g, '/')
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'stages-fail',
        vcs: 'git',
        checkGroups: [
          [`node -e "require('fs').appendFileSync(process.argv[1],'s1\\n');process.exit(1)" "${failTrace}"`],
          [`node -e "require('fs').appendFileSync(process.argv[1],'s2\\n')" "${failTrace}"`]
        ],
        landing: { target: 'main' }
      })
    )
    const failProj = projects.reloadProject(project.id) ?? project
    const failRes = await land(failProj, taskId, ws, branch, 'commit-and-verify')
    expect(failRes.ok).toBe(false)
    expect(readFileSync(failTrace, 'utf8').split('\n').filter(Boolean)).toEqual(['s1'])
  })
})

/**
 * Per-project post-landing commands (t722): a project that declares them runs them in its own
 * trunk checkout after a merge lands, e.g. a deploy script. Real git and real commands
 * throughout — the question is what runs where, so a stubbed spawn would prove nothing.
 *
 * ⛔ `node -e` rather than a shell builtin: the runner uses `shell: true`, which is `cmd.exe`
 * on Windows and `sh` elsewhere, and neither shares builtins. Node is the one runtime every
 * platform this suite runs on already has.
 */
describe('post-landing commands', () => {
  const marker = (root: string): string =>
    `node -e "require('node:fs').writeFileSync('${join(root, 'deployed.txt').replace(/\\/g, '/')}','go')"`
  const fail = `node -e "process.exit(1)"`

  /** A trunk on `main` plus a worktree holding a branch with one real commit. */
  function seedPostLanding(branch: string): { project: Project; taskId: string; root: string; ws: string } {
    seq += 1
    const root = makeRepo(`postland${seq}`)
    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `postland ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    const ws = join(dir, `postland${seq}-ws`)
    git(root, 'worktree', 'add', '-b', branch, ws, 'main')
    writeFileSync(join(ws, 'work.txt'), 'agent work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'the agent did the work')
    return { project, taskId: task.id, root, ws }
  }

  /** `setProjectPostLanding` writes `project.json` into the trunk, which must be committed:
   * `merge-local` refuses a trunk with uncommitted files in it. */
  function declare(project: Project, root: string, commands: string[]): Project {
    const updated = projects.setProjectPostLanding(project.id, commands)
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'declare the post-landing commands')
    return updated
  }

  it('runs after a merge, in the trunk, and says so on the thread', async () => {
    const branch = 'warmstart/t900-postland'
    const { project, taskId, root, ws } = seedPostLanding(branch)
    const updated = declare(project, root, [marker(root)])

    const result = await landing.landTask({
      project: updated,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })

    expect(result.ok, result.reason).toBe(true)
    expect(existsSync(join(root, 'deployed.txt'))).toBe(true)
    expect(tasks.messagesFor(taskId).map(messageBody).join('\n')).toContain('Post-landing')
  }, 30_000)

  it('a failing step keeps the landing landed, reports, and stops the list', async () => {
    const branch = 'warmstart/t901-postland-fail'
    const { project, taskId, root, ws } = seedPostLanding(branch)
    const updated = declare(project, root, [fail, marker(root)])

    const result = await landing.landTask({
      project: updated,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })

    // ⛔ The merge already happened: a red deploy step is a message, never an un-landing.
    expect(result.ok, result.reason).toBe(true)
    expect(git(root, 'rev-parse', 'main')).toBe(git(root, 'rev-parse', 'HEAD'))
    expect(existsSync(join(root, 'deployed.txt'))).toBe(false)
    expect(tasks.messagesFor(taskId).map(messageBody).join('\n')).toContain('Post-landing step failed')
  }, 30_000)

  it('does not run when nothing merged', async () => {
    const { project, taskId, root } = seedTask('warmstart/t902-postland-verify')
    writeFileSync(join(root, 'new.txt'), 'a real change\n')
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'a real change')
    const updated = declare(project, root, [marker(root)])

    const result = await landing.landTask({
      project: updated,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch: 'warmstart/t902-postland-verify',
      policy: 'commit-and-verify'
    })

    expect(result.ok, result.reason).toBe(true)
    expect(existsSync(join(root, 'deployed.txt'))).toBe(false)
  }, 30_000)
})

describe('slow landing verification warning (t1715)', () => {
  it('returns null under the 60s threshold and names the slowest check at or above it', () => {
    expect(
      landing.formatSlowLandingChecksWarning(59_999, [{ command: 'npm test', elapsedMs: 59_999 }])
    ).toBeNull()
    expect(
      landing.formatSlowLandingChecksWarning(90_000, [{ command: 'npm test', elapsedMs: 90_000 }], 0)
    ).toBeNull()

    const msg = landing.formatSlowLandingChecksWarning(68_400, [
      { command: 'npm run typecheck', elapsedMs: 2_300 },
      { command: 'npm test', elapsedMs: 49_200 },
      { command: 'npm run lint', elapsedMs: 16_900 }
    ])
    expect(msg).not.toBeNull()
    expect(msg).toContain('68.4s')
    expect(msg).toContain('target <60s')
    expect(msg).toContain('npm test')
    expect(msg).toContain('49.2s')
    expect(msg).toContain('Action item:')
  })
})
