import { existsSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { git } from '../testkit.js'
import { jjDriver } from './jj.js'
import { createJjIntegrationHarness, probeJjHost, runJjSync, type JjIntegrationHarness } from './jj.test-helpers.js'

const jjHost = probeJjHost()

describe.skipIf(!jjHost.available)(`jjDriver colocated workflows (${jjHost.reason})`, () => {
  let harness: JjIntegrationHarness

  beforeAll(() => {
    harness = createJjIntegrationHarness()
  })

  afterAll(() => {
    harness.teardown()
  })

  it('supports empty-branch catching up, trunk checks, dirty rescue, and fast-forward', async () => {
    const bareRemote = harness.makeBareRemote('b2.git')

    const project = harness.initColocatedProject('r2')
    git(project.root, 'remote', 'add', 'origin', bareRemote)
    git(project.root, 'push', '-u', 'origin', 'main')

    // Put trunk @ on a clean empty undescribed child of main (how jj leaves a trunk working copy).
    runJjSync(project.root, 'new', 'main')
    expect(await jjDriver.currentBranch(project.root)).toBeNull()
    expect(await jjDriver.trunkBranch(project.root, 'main')).toBe('main')
    expect(await jjDriver.trunkNotReady(project.root, 'main')).toBeNull()

    // Dirty undescribed trunk @ blocks trunkNotReady; switching trunk @ to another bookmark blocks too.
    writeFileSync(join(project.root, 'scratch.txt'), 'uncommitted trunk edit\n')
    const dirtyReason = await jjDriver.trunkNotReady(project.root, 'main')
    expect(dirtyReason).toContain('uncommitted file(s)')
    expect(dirtyReason).toContain('scratch.txt')
    rmSync(join(project.root, 'scratch.txt'))
    // Re-snapshot clean trunk before next check.
    runJjSync(project.root, 'status')
    expect(await jjDriver.trunkNotReady(project.root, 'main')).toBeNull()

    // Secondary workspace with an untouched empty task bookmark reads 0 unlanded commits.
    const wsPath = join(harness.shortDir, 'w2-land')
    await jjDriver.addWorkspace(project, wsPath, 'main')
    await jjDriver.switchBranch(wsPath, 'warmstart/t-empty', 'main')
    expect(await jjDriver.commitsOnlyOn(wsPath, 'warmstart/t-empty', 'main')).toBe(0)
    expect(await jjDriver.hasUncommittedChanges(wsPath)).toBe(false)

    // Advance main and verify catchUpEmptyBranch moves the empty task bookmark forward.
    writeFileSync(join(project.root, 'main-move.txt'), 'main v1\n')
    runJjSync(project.root, 'describe', '-m', 'advance main')
    runJjSync(project.root, 'bookmark', 'set', 'main', '-r', '@')
    runJjSync(project.root, 'new', 'main')
    const movedMainSha = git(project.root, 'rev-parse', 'main')

    await jjDriver.catchUpEmptyBranch(wsPath, 'warmstart/t-empty', 'main')
    expect(git(wsPath, 'rev-parse', 'warmstart/t-empty^')).toBe(movedMainSha)
    expect(existsSync(join(wsPath, 'main-move.txt'))).toBe(true)
    expect(await jjDriver.commitsOnlyOn(wsPath, 'warmstart/t-empty', 'main')).toBe(0)

    // Write work on wsPath without describing it: hasUncommittedChanges is true and rescueDirty
    // stamps a RESCUE_TRAILER in-place; once described by the agent, hasUncommittedChanges is false.
    writeFileSync(join(wsPath, 'work.txt'), 'uncommitted task work\n')
    expect(await jjDriver.hasUncommittedChanges(wsPath)).toBe(true)
    const rescuedInPlace = await jjDriver.rescueDirty(wsPath, 'warmstart/t-empty')
    expect(rescuedInPlace).not.toBeNull()
    expect(rescuedInPlace?.files).toBe(1)
    expect(await jjDriver.rescue(wsPath)).toEqual({ sha: rescuedInPlace!.sha, files: 1 })
    expect(await jjDriver.hasUncommittedChanges(wsPath)).toBe(false)

    // Amend into a real agent commit without rescue trailer on warmstart/t-work.
    await jjDriver.switchBranch(wsPath, 'warmstart/t-work', 'main')
    writeFileSync(join(wsPath, 'feature.txt'), 'clean task work\n')
    runJjSync(wsPath, 'describe', '-m', 'feat: add feature.txt')
    expect(await jjDriver.rescue(wsPath)).toBeNull()
    expect(await jjDriver.hasUncommittedChanges(wsPath)).toBe(false)
    expect(await jjDriver.commitsOnlyOn(wsPath, 'warmstart/t-work', 'main')).toBe(1)

    // Advance main non-conflictingly, rebase warmstart/t-work, then fastForwardTrunk.
    writeFileSync(join(project.root, 'other.txt'), 'other main file\n')
    runJjSync(project.root, 'describe', '-m', 'main unrelated')
    runJjSync(project.root, 'bookmark', 'set', 'main', '-r', '@')
    runJjSync(project.root, 'new', 'main')

    const cleanRebase = await jjDriver.rebaseBranch(wsPath, 'warmstart/t-work', 'main')
    expect(cleanRebase).toEqual({ ok: true })
    const featureSha = git(wsPath, 'rev-parse', 'warmstart/t-work')
    await jjDriver.fastForwardTrunk(project, 'main', 'warmstart/t-work', featureSha)
    expect(git(project.root, 'rev-parse', 'main')).toBe(featureSha)
    expect(existsSync(join(project.root, 'feature.txt'))).toBe(true)
    expect(await jjDriver.trunkNotReady(project.root, 'main')).toBeNull()
  }, 90_000)
})
