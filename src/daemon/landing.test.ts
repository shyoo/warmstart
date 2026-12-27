import { existsSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { FinishPolicy, LandingResult, Project } from '@shared/tasks.js'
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


/**
 * The levels that never touch a remote.
 *
 * ⛔ The default pushed the trunk until 2026-08-30, and every push to `main` started a ten-job CI
 * matrix — 103 runs in five days on this install, and an exhausted allowance. `commit-and-merge`
 * does everything `commit-and-push` does except the push.
 */
describe('landing without a remote', () => {
  /** A trunk on `main` plus a worktree holding a branch with one real commit. */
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

  it('merges into a clean trunk and never reaches for a remote', async () => {
    const branch = 'warmstart/t80-local'
    const { project, taskId, root, ws } = seedLocal(branch)
    const before = git(root, 'rev-parse', 'main')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(true)
    expect(result.strategy).toBe('merge-local')
    expect(git(root, 'rev-parse', 'main')).not.toBe(before)
    // ⛔ The whole point: the work moved and nothing was pushed.
    expect(result.reason).toContain('Not pushed')
    // The branch is retired once the trunk provably contains it.
    expect(git(root, 'branch', '--list', branch)).toBe('')
  }, 20_000)

  /**
   * ⛔ **What the operator is told, against what actually happened.** The message used to be
   * *"Landed as a166a6a onto main."* and nothing else: four things the landing had just done — it
   * checked, it fast-forwarded, it did not push, it deleted a branch it had proved was empty — were
   * known at the moment they were worth saying and thrown away. These assert the facts reach the
   * result, so the sentence cannot go back to being a claim nobody can check.
   */
  it('carries what it verified, whether it pushed, and what became of the branch', async () => {
    const branch = 'warmstart/t81-told'
    const { project, taskId, root, ws } = seedLocal(branch)
    // ⚠️ Two commands, so `checksPassed` is a count that could be wrong rather than a boolean that
    // could not. Both are read-only git invocations that exit 0 on every platform this runs on.
    const checked = projects.setProjectChecks(project.id, [
      'git --version',
      'git status --porcelain'
    ])
    // ⛔ Committed, not left in the working tree: `setProjectChecks` writes `project.json` into the
    // trunk, and `merge-local` refuses to merge into a trunk with uncommitted files in it — which
    // is the correct behaviour and would make this a test of the fixture instead of the message.
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'declare the project checks')

    const result = await land(checked, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok, result.reason).toBe(true)
    expect(result.checksPassed).toBe(2)
    expect(result.pushed).toBe(false)
    expect(result.branchDeleted).toBe(true)

    const said = tasks.messagesFor(taskId).map(messageBody).join('\n')
    expect(said).toContain('Landed as')
    expect(said).toContain('2 project checks passed')
    expect(said).toContain('not pushed')
    expect(said).toContain('deleted')
  }, 30_000)

  it('runs project checks with spawnEnv augmented PATH even when host PATH is minimal', async () => {
    if (process.platform === 'win32') return
    seq += 1
    const root = makeRepo(`checkpath${seq}`)
    const project = projects.addProject({ root })
    const taskId = tasks.createTask({
      title: `checkpath task ${seq}`,
      projectId: project.id
    }).id
    const branch = `warmstart/t${seq}-checkpath`
    const ws = join(dir, `checkpath${seq}-ws`)
    git(root, 'worktree', 'add', '-b', branch, ws, 'main')
    writeFileSync(join(ws, 'work.txt'), 'content')
    git(ws, 'add', 'work.txt')
    git(ws, 'commit', '-m', 'add work')

    const checked = projects.setProjectChecks(project.id, [
      'node -e "if (!process.env.PATH) process.exit(1)"'
    ])
    git(root, 'add', '-A')
    git(root, 'commit', '-m', 'declare check')

    const origPath = process.env.PATH
    try {
      process.env.PATH = '/usr/bin:/bin'
      const result = await land(checked, taskId, ws, branch, 'commit-and-merge')
      expect(result.ok, result.reason).toBe(true)
      expect(result.checksPassed).toBe(1)
    } finally {
      process.env.PATH = origPath
    }
  }, 30_000)

  it('merges split work into the planner branch and leaves main untouched', async () => {
    seq += 1
    const root = makeRepo(`local${seq}`)
    const project = projects.addProject({ root })
    const plannerTask = tasks.createTask({
      title: `planner ${seq}`,
      projectId: project.id,
      kind: 'plan'
    })
    const plannerBranch = tasks.plannerBranchFor(project, plannerTask)!
    git(root, 'branch', plannerBranch, 'main')
    const mainBefore = git(root, 'rev-parse', 'main')

    const childBranch = `warmstart/t${seq + 100}-child`
    const childTask = tasks.createTask({
      title: `child ${seq}`,
      projectId: project.id,
      parentTaskId: plannerTask.id
    })
    const ws = join(dir, `local${seq}-ws`)
    git(root, 'worktree', 'add', '-b', childBranch, ws, plannerBranch)
    writeFileSync(join(ws, 'piece.txt'), 'piece work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'the piece did the work')

    const result = await land(project, childTask.id, ws, childBranch, 'commit-and-merge')

    expect(result.ok, result.reason).toBe(true)
    expect(result.strategy).toBe('merge-branch')
    // Main was NOT moved
    expect(git(root, 'rev-parse', 'main')).toBe(mainBefore)
    // Planner branch WAS moved to include the child commit
    expect(git(root, 'log', '-1', '--oneline', plannerBranch)).toContain('the piece did the work')
    // Child branch was retired
    expect(git(root, 'branch', '--list', childBranch)).toBe('')
  }, 20_000)

  /**
   * ⛔ **This has to happen at the landing or it never can.** `retireBranch` deletes the branch two
   * lines after the merge, and from then on the task's commits are in the trunk's history with
   * nothing identifying which ones they are. There is no backfill — `runs.trunk_sha_before` is read
   * at dispatch, before the rebase, so it is not a parent of what landed.
   */
  it('records the commit range it landed, and both ends still resolve after the branch is gone', async () => {
    const branch = 'warmstart/t86-range'
    const { project, taskId, root, ws } = seedLocal(branch)
    const base = git(root, 'rev-parse', 'main')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')
    expect(result.ok).toBe(true)

    const landed = tasks.requireTask(taskId)
    expect(landed.landedBaseSha).toBe(base)
    expect(landed.landedHeadSha).toBe(result.commit)
    // ⛔ The branch is gone, and the range still answers — which is the only reason to record it.
    expect(git(root, 'branch', '--list', branch)).toBe('')
    expect(git(root, 'rev-parse', `${landed.landedBaseSha}^{commit}`)).toBe(base)
    expect(
      git(root, 'diff', '--name-only', `${landed.landedBaseSha}..${landed.landedHeadSha}`)
    ).toContain('work.txt')
  })

  it('records nothing when the landing did not land, so no range points at unlanded work', async () => {
    const branch = 'warmstart/t87-norange'
    const { project, taskId, ws } = seedLocal(branch)
    // A trunk on another branch: the merge refuses and the work stays put.
    git(join(dir, `local${seq}`), 'switch', '-c', 'operators-own-branch')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')
    expect(result.ok).toBe(false)
    const after = tasks.requireTask(taskId)
    expect(after.landedBaseSha).toBeNull()
    expect(after.landedHeadSha).toBeNull()
  })

  it('⛔ refuses to merge into a trunk somebody is working in, and keeps the branch', async () => {
    const branch = 'warmstart/t81-busy'
    const { project, taskId, root, ws } = seedLocal(branch)
    // The operator, mid-edit. This is the ordinary state of the trunk on a working day.
    writeFileSync(join(root, 'README.md'), '# fixture\nhalf-written local change\n')
    const before = git(root, 'rev-parse', 'main')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('uncommitted file')
    // ⛔ Nothing was stashed, reset or merged. The operator's work is untouched and so is the branch.
    expect(git(root, 'rev-parse', 'main')).toBe(before)
    expect(git(root, 'status', '--porcelain')).toContain('README.md')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
    // And the agent's commit is still on it, which is what makes this recoverable.
    expect(git(ws, 'log', '--oneline', '-1')).toContain('the agent did the work')
  // This creates a real repository and worktree. Windows can spend more than Vitest's default 5s
  // on its filesystem bookkeeping without the safety check or its result being stalled.
  }, 20_000)

  /**
   * ⛔ **t259: a dirty trunk was discovered only after the rebase and the project checks had run.**
   * The landing failed late with a bare count, after spending both. The trunk is now checked in
   * `canLand` — before anything runs — and the reason names the files, split into tracked and
   * untracked, instead of a number. Uses real git: the defect lived in what was asked, and when.
   */
  it('refuses before running anything when the trunk has untracked files, and names them', async () => {
    const branch = 'warmstart/t88-untracked'
    const { project, taskId, root, ws } = seedLocal(branch)
    // The operator, mid-scribble: one modified file and one untracked one.
    writeFileSync(join(root, 'README.md'), '# fixture\nhalf-written local change\n')
    writeFileSync(join(root, 'scratch-note.txt'), 'operator scribble\n')
    const before = git(root, 'rev-parse', 'main')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('scratch-note.txt')
    expect(result.reason).toContain('README.md')
    expect(result.reason).toContain('untracked')
    // ⛔ Nothing was stashed, reset or merged. The operator's work is untouched and so is the branch.
    expect(git(root, 'rev-parse', 'main')).toBe(before)
    expect(git(root, 'status', '--porcelain')).toContain('scratch-note.txt')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
    // And the agent's commit is still on it, which is what makes this recoverable.
    expect(git(ws, 'log', '--oneline', '-1')).toContain('the agent did the work')
  }, 20_000)

  it('fails on the trunk before the project checks, not on the checks', async () => {
    const branch = 'warmstart/t89-checks-skipped'
    const { project, taskId, root, ws } = seedLocal(branch)
    // A check that would fail if it ever ran, plus a trunk that must stop the landing first.
    // ⚠️ `setProjectChecks` writes `project.json` into the trunk uncommitted, which is itself
    // part of the blockage — the assertion is that the failure names the trunk, not the check.
    const checked = projects.setProjectChecks(project.id, ['git nope-this-is-not-a-command'])
    writeFileSync(join(root, 'scratch-note.txt'), 'operator scribble\n')

    const result = await land(checked, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('trunk')
    expect(result.reason).toContain('scratch-note.txt')
    expect(result.reason).not.toContain('checks failed')
  }, 20_000)

  it('re-checks the trunk inside the landing itself, for dirt that arrived after canLand', async () => {
    const branch = 'warmstart/t90-late-dirt'
    const { project, taskId, root, ws } = seedLocal(branch)
    writeFileSync(join(root, 'late-scribble.txt'), 'arrived after the preflight\n')

    // ⚠️ Straight at the strategy, past `canLand`: this is the re-check before the rebase.
    const result = await landing.mergeLocal.land({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy: 'commit-and-merge'
    })

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('late-scribble.txt')
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
  }, 20_000)

  it('says which branch is in the way when the trunk is on another one', async () => {
    const branch = 'warmstart/t82-elsewhere'
    const { project, taskId, root, ws } = seedLocal(branch)
    git(root, 'switch', '-c', 'operators-own-branch')

    const result = await land(project, taskId, ws, branch, 'commit-and-merge')

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('operators-own-branch')
  })

  it('verifies without merging, and says so when there is nothing to verify with', async () => {
    const branch = 'warmstart/t83-verify'
    const { project, taskId, root, ws } = seedLocal(branch)
    const before = git(root, 'rev-parse', 'main')

    const result = await land(project, taskId, ws, branch, 'commit-and-verify')

    expect(result.ok).toBe(true)
    expect(result.strategy).toBe('verify-only')
    // ⛔ The fixture declares no `check` commands, and an empty list must never read as a clean
    // verification — that is the first day of every project.
    expect(result.reason).toContain('nothing was verified')
    expect(git(root, 'rev-parse', 'main')).toBe(before)
    expect(git(root, 'branch', '--list', branch)).toContain(branch)
    // ⛔ t903: t902's thread read *"Landed as `undefined` onto `general`"* here. Nothing moved, so
    // nothing may say it landed — and not under the event salvage and the push reconciler read.
    const said = tasks.messagesFor(taskId).at(-1)!
    expect(said.text).toBe(`Committed on \`${branch}\`; nothing verified and nothing landed`)
    expect(said.event).toBe('landing.kept')
  })

  it('reports a failing check instead of calling the task done', async () => {
    const branch = 'warmstart/t84-red'
    const { project, taskId, ws, root } = seedLocal(branch)
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'red',
        vcs: 'git',
        check: ['git nope-this-is-not-a-command'],
        landing: { target: 'main' }
      })
    )
    const reloaded = projects.reloadProject(project.id) ?? project

    const result = await land(reloaded, taskId, ws, branch, 'commit-and-verify')

    expect(result.ok).toBe(false)
    expect(result.reason).toContain('checks failed')
    // ⛔ The commit stays. Destroying committed work is the one thing this tool refuses to do.
    expect(git(ws, 'log', '--oneline', '-1')).toContain('the agent did the work')
  })

  it('hands back a failing check’s output without its colour codes, and names the failure', async () => {
    // ⭐ t344/t347 (2026-09-11): vitest's escape codes reached the thread verbatim — `←[31m←[1m FAIL`
    // in the chat — and the same bytes went to the agent inside the retry instruction. The check
    // here colours its own output and is told not to, exactly as a real runner would be; the strip
    // is for the ones that do not listen.
    const branch = 'warmstart/t86-colour'
    const { project, taskId, ws, root } = seedLocal(branch)
    const red = 'process.stdout.write(\'\\x1b[31m\\x1b[1m FAIL \\x1b[22m\\x1b[39m the-red-test\\n\'); process.exit(1)'
    writeFileSync(
      join(root, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: 'colour',
        vcs: 'git',
        check: [`node -e "${red}"`],
        landing: { target: 'main' }
      })
    )
    const reloaded = projects.reloadProject(project.id) ?? project

    const result = await land(reloaded, taskId, ws, branch, 'commit-and-verify')

    expect(result.ok).toBe(false)
    expect(result.checkOutput ?? '').toContain('FAIL')
    expect(result.checkOutput ?? '').toContain('the-red-test')
    expect(result.checkOutput ?? '').not.toContain('')
    // ⛔ And the thread copy — which is what `resolveChecksOnTask` sends the agent — is clean too.
    // ⚠️ Text *and* detail: the line is one sentence and the check output lives behind it, which is
    // exactly what `resolveChecksOnTask` reads through `messageBody`.
    const said = tasks.messagesFor(taskId).map((m) => (m.detail ? `${m.text}\n${m.detail}` : m.text)).join('\n')
    expect(said).toContain('the-red-test')
    expect(said).not.toContain('')
  })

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
      JSON.stringify({ schema_version: 1, name: 'waiter-proj', vcs: 'git', check: [`node -e "process.exit(0)"`], landing: { target: 'main' } })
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
      JSON.stringify({ schema_version: 1, name: 'next-proj', vcs: 'git', check: [`node -e "process.exit(0)"`], landing: { target: 'main' } })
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
    const { project } = seedLocal('warmstart/t85-which')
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
 * Which commits a landing says are **this task's**.
 *
 * ⭐ **t369, 2026-09-11.** The operator opened a finished conversation and found 23 commits under
 * *commits in this task*, of which the task had written one. They were all real and the push really
 * did put them on the remote — they were the twenty-two earlier landings sitting unpushed on the
 * operator's local `main`, which the branch had been rebased on top of. `task_commits` is read as
 * *"where did this task's work go"* and fed to the quality reviewer as the diff to grade, so a
 * generous range is not a cosmetic problem.
 *
 * ⚠️ A real remote, because the whole shape is *the local trunk is ahead of `origin`* and there is
 * no way to build that without one.
 */

describe('what a landing tells the operator it did', () => {
  const base = {
    strategy: 'merge-local' as const,
    ok: true as const,
    commit: '98f200abcdef1234',
    branch: 'warmstart/t239-thing'
  }

  it('keeps the headline shape the salvage parser reads back off the thread', () => {
    // ⛔ `taskcommits.ts` recovers the commits of every task that landed before `task_commits`
    //    existed by matching this opening. Reword it and 200 tasks quietly stop being reviewable.
    const said = landing.landedMessage(base, 'main', null)
    expect(said.headline).toBe('Landed as `98f200ab` onto `main`')
    // ⚠️ And a landing that *did* push says so on the line, without disturbing that opening.
    expect(landing.landedMessage({ ...base, pushed: true }, 'main', null).headline).toBe(
      'Landed as `98f200ab` onto `main` and pushed to `origin/main`'
    )
    expect(landing.landedMessage({ ...base, pushed: false }, 'main', null).headline).toContain(
      '**not pushed**'
    )
    // ⛔ And the detail never repeats it: one thread row must not carry two headlines for
    //    `salvageLandedCommits` to count twice.
    expect(said.detail).not.toContain('Landed as')
  })
  const detailOf = (...args: Parameters<typeof landing.landedMessage>): string =>
    landing.landedMessage(...args).detail


  it('says what it verified, how far the work went, and what became of the branch', () => {
    const said = detailOf(
      { ...base, checksPassed: 4, pushed: false, branchDeleted: true },
      'main',
      null
    )
    expect(said).toContain('4 project checks passed')
    // ⛔ The push itself is on the headline now; what the detail adds is the consequence.
    expect(said).toContain('ahead of the remote')
    expect(said).not.toContain('**not pushed**')
    expect(said).toContain('`warmstart/t239-thing` held nothing `main` does not now have')
  })

  it('calls a project with no check commands unverified, which is not a smaller kind of verified', () => {
    const said = detailOf({ ...base, checksPassed: 0 }, 'main', null)
    expect(said).toContain('Nothing was verified')
    expect(said).not.toContain('passed')
  })

  it('says nothing at all about verification for a strategy that does not verify', () => {
    // ⚠️ `open-pr` deliberately runs no checks locally — a pull request exists so that CI and a
    //    person do that — so the honest report is silence, not a claim in either direction.
    const said = detailOf(base, 'main', null)
    expect(said).not.toContain('verified')
    expect(said).not.toContain('Verified')
  })

  it('says a branch was kept rather than pretending it was tidied', () => {
    const said = detailOf({ ...base, branchDeleted: false }, 'main', null)
    expect(said).toContain('was kept')
  })

  it('names the remote on the headline when the work was pushed, and only then', () => {
    // ⭐ On the *line*, not behind the ⓘ: an operator who asked for commit·verify·merge·push could
    //    not tell from *"Landed as `x` onto `main`"* whether the push had happened (t369).
    const pushed = landing.landedMessage({ ...base, pushed: true }, 'main', null)
    expect(pushed.headline).toContain('`origin/main`')
    expect(pushed.detail).not.toContain('origin/')
    // ⚠️ A strategy that cannot say either way says neither, in both places.
    const silent = landing.landedMessage(base, 'main', null)
    expect(silent.headline).not.toContain('origin/')
    expect(silent.detail).not.toContain('origin/')
    expect(silent.headline).not.toContain('pushed')
  })

  it('counts the commits only when there is more than one to count', () => {
    // ⚠️ "1 commit, tipped by that one" is the headline again in more words.
    expect(detailOf({ ...base, commitsLanded: 3 }, 'main', null)).toContain('3 commits')
    expect(detailOf({ ...base, commitsLanded: 1 }, 'main', null)).not.toContain('commits,')
  })

  it('still says it queued, which is the only evidence the land queue ran', () => {
    expect(detailOf(base, 'main', { seq: 26 })).toContain('queued behind t26')
  })

  it('formats pull-request headline with URL and pushed detail', () => {
    const prResult: LandingResult = {
      strategy: 'pull-request',
      ok: true,
      commit: '822178fc94768bd9',
      branch: 'warmstart/t372-issue-132',
      pushed: true,
      prUrl: 'https://github.com/shyoo/awardtracker/pull/138'
    }
    const msg = landing.landedMessage(prResult, 'main', null)
    expect(msg.headline).toBe(
      'Pull request opened for `822178fc` into `main`: https://github.com/shyoo/awardtracker/pull/138'
    )
    expect(msg.detail).toContain('Pushed to `origin/warmstart/t372-issue-132`.')
  })

  it('formats pull-request headline cleanly without URL when URL is not reported', () => {
    const prResult: LandingResult = {
      strategy: 'pull-request',
      ok: true,
      commit: '822178fc94768bd9',
      branch: 'warmstart/t372-issue-132',
      pushed: true
    }
    const msg = landing.landedMessage(prResult, 'main', null)
    expect(msg.headline).toBe('Pull request opened for `822178fc` into `main`')
    expect(msg.detail).toContain('Pushed to `origin/warmstart/t372-issue-132`.')
  })
})


describe('a trunk that cannot be read because its config names a work tree git cannot enter', () => {
  it('is repaired before the landing asks, rather than sent to a person', async () => {
    seq += 1
    const root = makeRepo(`poisoned${seq}`)
    const config = join(root, '.git', 'config')
    writeFileSync(config, readFileSync(config, 'utf8').replace('[core]', '[core]\n\tworktree = /mnt/c/somewhere/ws3'))
    expect(() => git(root, 'rev-parse', '--abbrev-ref', 'HEAD')).toThrow()
    expect(await landing.trunkNotReady(root, 'main')).toBeNull()
    expect(readFileSync(config, 'utf8')).not.toMatch(/worktree = /)
    expect(git(root, 'rev-parse', '--abbrev-ref', 'HEAD')).toBe('main')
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

describe('non-git projects take the non-branching landing path', () => {
  it('refuses landing for vcs=none with the non-git outcome', async () => {
    const branch = 'warmstart/t910-none'
    const { project, taskId, root } = seedTask(branch)
    const nonGitProject: Project = { ...project, vcs: 'none' }

    const result = await landing.landTask({
      project: nonGitProject,
      task: tasks.requireTask(taskId),
      workspacePath: root,
      branch,
      policy: 'commit-and-merge'
    })

    expect(result).toEqual({
      strategy: 'leave-branch',
      ok: false,
      branch,
      reason: 'project is not a git repository'
    })
    expect(tasks.requireTask(taskId).status).toBe('awaiting_human')
  })
})
