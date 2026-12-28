import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Project } from '@shared/tasks.js'
import { launchArgs, spawnEnv, which } from './which.js'
import { createLandingHarness, type LandingHarness } from './landing.test-helpers.js'

export interface JjLandingHarness extends LandingHarness {
  jjDir: string
  jjExec: (cwd: string, ...args: string[]) => string
  makeJjProject: (opts?: { withRemote?: boolean }) => { project: Project; root: string; bareRemote?: string }
  nextJjSeq: () => number
  currentJjSeq: () => number
  teardownJj: () => void
}

export async function createJjLandingHarness(): Promise<JjLandingHarness> {
  const h = await createLandingHarness()
  const jjDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'jjl-')))
  if (jjDir.length > 88) {
    throw new Error(`Temp directory too long for jj 0.46 106-char limit test fixture: ${jjDir}`)
  }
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
  let jjSeq = 0
  const jjTemplates = new Map<string, string>()
  function baseGitTemplate(withRemote: boolean): string {
    const key = withRemote ? 'remote' : 'local'
    const existing = jjTemplates.get(key)
    if (existing) return existing
    const tpl = join(jjDir, `_tpl-${key}`)
    mkdirSync(join(tpl, '.warmstart'), { recursive: true })
    h.git(tpl, 'init', '--template=', '--initial-branch=main')
    h.git(tpl, 'config', 'user.name', 'agentyard test')
    h.git(tpl, 'config', 'user.email', 'test@example.invalid')
    h.git(tpl, 'config', 'gc.auto', '0')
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
    h.git(tpl, 'add', '-A')
    h.git(tpl, 'commit', '-m', 'initial')
    jjTemplates.set(key, tpl)
    return tpl
  }
  function makeJjProject(opts?: { withRemote?: boolean }) {
    jjSeq += 1
    const root = join(jjDir, `j${jjSeq}`)
    cpSync(baseGitTemplate(Boolean(opts?.withRemote)), root, { recursive: true })
    let bareRemote: string | undefined
    if (opts?.withRemote) {
      bareRemote = join(jjDir, `b${jjSeq}.git`)
      mkdirSync(bareRemote, { recursive: true })
      h.git(bareRemote, 'init', '--template=', '--bare', '--initial-branch=main')
      h.git(root, 'remote', 'add', 'origin', bareRemote)
      h.git(root, 'push', '-u', 'origin', 'main')
    }
    jjExec(root, 'git', 'init', '--colocate', root)
    jjExec(root, 'config', 'set', '--repo', 'user.name', 'agentyard test')
    jjExec(root, 'config', 'set', '--repo', 'user.email', 'test@example.invalid')
    jjExec(root, 'new', 'main')
    const project = h.projects.addProject({ root })
    return { project: { ...project, vcs: 'jj' as const }, root, bareRemote }
  }
  function teardownJj(): void {
    try {
      rmSync(jjDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Best-effort cleanup on Windows handles.
    }
    h.teardown()
  }
  return { ...h, jjDir, jjExec, makeJjProject, nextJjSeq: () => ++jjSeq, currentJjSeq: () => jjSeq, teardownJj }
}
