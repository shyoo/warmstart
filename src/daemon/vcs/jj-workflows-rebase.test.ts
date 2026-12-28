import { existsSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { git } from '../testkit.js'
import { jjDriver } from './jj.js'
import { createJjIntegrationHarness, probeJjHost, runJjSync, type JjIntegrationHarness } from './jj.test-helpers.js'

const jjHost = probeJjHost()

describe.skipIf(!jjHost.available)(`jjDriver colocated rebase and immutable workflows (${jjHost.reason})`, () => {
  let harness: JjIntegrationHarness

  beforeAll(() => {
    harness = createJjIntegrationHarness()
  })

  afterAll(() => {
    harness.teardown()
  })

  it('supports pushToTarget, retireBranch, fastForwardBranch CAS, reversible rebase, and stored conflict paths', async () => {
    const bareRemote = harness.makeBareRemote('b2-reb.git')

    const project = harness.initColocatedProject('r2-reb')
    git(project.root, 'remote', 'add', 'origin', bareRemote)
    git(project.root, 'push', '-u', 'origin', 'main')
    runJjSync(project.root, 'new', 'main')

    const wsPath = join(harness.shortDir, 'w2-reb')
    await jjDriver.addWorkspace(project, wsPath, 'main')

    // pushToTarget pushes a bookmark to origin/main and retireBranch removes it cleanly.
    await jjDriver.switchBranch(wsPath, 'warmstart/t-push', 'main')
    writeFileSync(join(wsPath, 'pushed.txt'), 'to remote main\n')
    runJjSync(wsPath, 'describe', '-m', 'feat: push to main')
    expect((await jjDriver.rebaseBranch(wsPath, 'warmstart/t-push', 'main')).ok).toBe(true)
    const pushedSha = git(wsPath, 'rev-parse', 'warmstart/t-push')
    await jjDriver.pushToTarget(wsPath, 'origin', 'warmstart/t-push', 'main')
    expect(git(bareRemote, 'rev-parse', 'refs/heads/main')).toBe(pushedSha)
    expect(await jjDriver.retireBranch(wsPath, project, 'warmstart/t-push')).toBe(true)
    expect(await jjDriver.branchExists(project, 'warmstart/t-push')).toBe(false)

    // Planner-branch fastForwardBranch + compare-and-swap check.
    await jjDriver.createBranch(project, 'warmstart/plan', 'main')
    const planOldSha = git(project.root, 'rev-parse', 'warmstart/plan')
    await jjDriver.switchBranch(wsPath, 'warmstart/child', 'warmstart/plan')
    writeFileSync(join(wsPath, 'child.txt'), 'child piece\n')
    runJjSync(wsPath, 'describe', '-m', 'feat: child')
    const childSha = git(wsPath, 'rev-parse', 'warmstart/child')
    await expect(
      jjDriver.fastForwardBranch(project, wsPath, 'warmstart/plan', childSha, '0'.repeat(40))
    ).rejects.toThrow(/moved/)
    await jjDriver.fastForwardBranch(project, wsPath, 'warmstart/plan', childSha, planOldSha)
    expect(git(project.root, 'rev-parse', 'warmstart/plan')).toBe(childSha)

    // Rebase conflict reverts via jj op revert and conflictedPaths reports stored conflict paths.
    await jjDriver.switchBranch(wsPath, 'warmstart/conflict', 'main')
    writeFileSync(join(wsPath, 'feature.txt'), 'branch side\n')
    runJjSync(wsPath, 'describe', '-m', 'branch edit feature')
    writeFileSync(join(project.root, 'feature.txt'), 'trunk side\n')
    runJjSync(project.root, 'describe', '-m', 'trunk edit feature')
    runJjSync(project.root, 'bookmark', 'set', 'main', '-r', '@')
    runJjSync(project.root, 'new', 'main')

    const conflictedRebase = await jjDriver.rebaseBranch(wsPath, 'warmstart/conflict', 'main')
    expect(conflictedRebase.ok).toBe(false)
    expect(await jjDriver.hasConflicts(wsPath, 'warmstart/conflict')).toBe(false)

    // Re-describe before forcing a stored conflict so jj produces a distinct commit SHA even within the same second.
    runJjSync(wsPath, 'describe', '-r', 'warmstart/conflict', '-m', 'branch edit feature (stored conflict)')
    runJjSync(wsPath, 'rebase', '-b', 'warmstart/conflict', '-d', 'main')
    expect(await jjDriver.hasConflicts(wsPath, 'warmstart/conflict')).toBe(true)
    expect(await jjDriver.conflictedPaths(wsPath, 'warmstart/conflict')).toEqual(['feature.txt'])
  }, 90_000)

  it('switches cleanly when an existing bookmark points to an immutable or shared commit (t1444)', async () => {
    const bareRemote = harness.makeBareRemote('b-imm.git')

    const project = harness.initColocatedProject('r-imm')
    git(project.root, 'remote', 'add', 'origin', bareRemote)
    git(project.root, 'push', '-u', 'origin', 'main')
    runJjSync(project.root, 'new', 'main')

    const wsPath = join(harness.shortDir, 'w-imm')
    await jjDriver.addWorkspace(project, wsPath, 'main')

    // 1. Bookmark pointing directly at immutable main@origin (exact t1444 failure mode):
    //    switchBranch creates a fresh mutable `@` on top and moves only the task bookmark onto `@`.
    const mainSha = git(project.root, 'rev-parse', 'main')
    await jjDriver.createBranch(project, 'warmstart/t1444-repro', 'main')
    await jjDriver.switchBranch(wsPath, 'warmstart/t1444-repro')
    expect(await jjDriver.currentBranch(wsPath)).toBe('warmstart/t1444-repro')
    expect(git(project.root, 'rev-parse', 'main')).toBe(mainSha)
    expect(git(wsPath, 'rev-parse', 'warmstart/t1444-repro^')).toBe(mainSha)
    expect(await jjDriver.commitsOnlyOn(wsPath, 'warmstart/t1444-repro', 'main')).toBe(0)

    // Subsequent catchUpEmptyBranch advances the fresh `@` cleanly when main moves forward.
    writeFileSync(join(project.root, 'upstream.txt'), 'moved\n')
    runJjSync(project.root, 'describe', '-m', 'advance main')
    runJjSync(project.root, 'bookmark', 'set', 'main', '-r', '@')
    runJjSync(project.root, 'new', 'main')
    const movedMainSha = git(project.root, 'rev-parse', 'main')
    await jjDriver.catchUpEmptyBranch(wsPath, 'warmstart/t1444-repro', 'main')
    expect(git(wsPath, 'rev-parse', 'warmstart/t1444-repro^')).toBe(movedMainSha)
    expect(existsSync(join(wsPath, 'upstream.txt'))).toBe(true)

    // 2. Bookmark pushed directly via `git push -u` becomes an untracked remote bookmark (immutable):
    //    switchBranch on resume creates a mutable follow-up `@` rather than failing `jj edit`.
    await jjDriver.switchBranch(wsPath, 'warmstart/t-remote-imm', 'main')
    writeFileSync(join(wsPath, 'pushed.txt'), 'v1\n')
    runJjSync(wsPath, 'describe', '-m', 'feat: pushed commit')
    runJjSync(wsPath, 'status')
    git(wsPath, 'push', '-u', 'origin', 'warmstart/t-remote-imm')
    const pushedSha = git(wsPath, 'rev-parse', 'warmstart/t-remote-imm')

    await jjDriver.park(project, wsPath)
    await jjDriver.switchBranch(wsPath, 'warmstart/t-remote-imm')
    expect(await jjDriver.currentBranch(wsPath)).toBe('warmstart/t-remote-imm')
    expect(git(wsPath, 'rev-parse', 'warmstart/t-remote-imm^')).toBe(pushedSha)
    writeFileSync(join(wsPath, 'followup.txt'), 'v2\n')
    runJjSync(wsPath, 'describe', '-m', 'feat: follow-up after push')
    expect(await jjDriver.commitsOnlyOn(wsPath, 'warmstart/t-remote-imm', 'main')).toBe(2)

    // 3. Repo with NO remote: `main` is mutable, so a bookmark created on `main` shares its commit
    //    with `main`. switchBranch still cuts a fresh `@` so edits never mutate `main` and
    //    currentBranch does not return `'main'`.
    const noRemoteProject = harness.initColocatedProject('r-noremote')
    runJjSync(noRemoteProject.root, 'new', 'main')
    const nrMainSha = git(noRemoteProject.root, 'rev-parse', 'main')
    const nrWs = join(harness.shortDir, 'w-nr')
    await jjDriver.addWorkspace(noRemoteProject, nrWs, 'main')
    await jjDriver.createBranch(noRemoteProject, 'warmstart/t-shared', 'main')

    await jjDriver.switchBranch(nrWs, 'warmstart/t-shared')
    expect(await jjDriver.currentBranch(nrWs)).toBe('warmstart/t-shared')
    expect(git(noRemoteProject.root, 'rev-parse', 'main')).toBe(nrMainSha)
    expect(git(nrWs, 'rev-parse', 'warmstart/t-shared^')).toBe(nrMainSha)
  }, 90_000)
})
