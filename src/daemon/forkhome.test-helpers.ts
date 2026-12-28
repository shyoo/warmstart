import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { vi } from 'vitest'

export const UP_URL = 'https://github.com/Upstream-Org/thing.git'
export const FORK_URL = 'https://github.com/me/thing.git'

export interface ForkHomeHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  tasks: typeof import('./tasks.js')
  setup: typeof import('./projectsetup.js')
  upstream: typeof import('./upstream.js')
  repotrust: typeof import('./repotrust.js')
  spawn: typeof import('./spawn.js')
  git: (cwd: string, ...args: string[]) => string
  url: (cwd: string, remote: string) => string
  commitFile: (cwd: string, name: string, content: string, message: string) => string
  seed: (layout: 't897' | 'home') => { root: string; upBare: string; forkBare: string; base: string; forkOnly: string }
  fakeGh: (permission: string, prUrl?: string) => string[][]
  resetCaches: () => void
  teardown: () => void
}

export async function createForkHomeHarness(): Promise<ForkHomeHarness> {
  const dir = mkdtempSync(join(tmpdir(), 'agentyard-forkhome-'))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const tasks = await import('./tasks.js')
  const setup = await import('./projectsetup.js')
  const upstream = await import('./upstream.js')
  const repotrust = await import('./repotrust.js')
  const spawn = await import('./spawn.js')
  const { stubCliPath } = await import('./testkit.js')
  const undoGh = stubCliPath('gh')
  db.openDb(join(dir, 'forkhome.db'))
  let seq = 0
function git(cwd: string, ...args: string[]): string {
  return execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()
}

/** ⚠️ As configured: `git remote get-url` applies the `insteadOf` rewrite these fixtures rely on. */
function url(cwd: string, remote: string): string {
  return git(cwd, 'config', '--get', `remote.${remote}.url`)
}

function commitFile(cwd: string, name: string, content: string, message: string): string {
  writeFileSync(join(cwd, name), content)
  git(cwd, 'add', '-A')
  git(cwd, 'commit', '-q', '-m', message)
  return git(cwd, 'rev-parse', 'HEAD')
}

interface SeedTemplate {
  upBare: string
  forkBare: string
  root: string
  base: string
  forkOnly: string
}

const seedTemplates: Partial<Record<'t897' | 'home', SeedTemplate>> = {}

function buildSeedTemplate(layout: 't897' | 'home'): SeedTemplate {
  const tplDir = join(dir, `_tpl-${layout}`)
  mkdirSync(tplDir, { recursive: true })
  const upBare = join(tplDir, 'up.git')
  const forkBare = join(tplDir, 'fork.git')
  const work = join(tplDir, 'seedwork')
  mkdirSync(work)
  git(work, 'init', '-q', '--template=', '-b', 'main')
  git(work, 'config', 'user.email', 'test@example.invalid')
  git(work, 'config', 'user.name', 'Test')
  git(work, 'config', 'gc.auto', '0')
  const base = commitFile(work, 'README.md', 'upstream\n', 'upstream: first')
  git(tplDir, 'init', '-q', '--template=', '--bare', '-b', 'main', upBare)
  git(work, 'push', '-q', upBare, 'main')
  const forkOnly = commitFile(work, 'AGENTS.md', 'my own notes\n', 'fork: my own AGENTS.md')
  git(tplDir, 'init', '-q', '--template=', '--bare', '-b', 'main', forkBare)
  git(work, 'push', '-q', forkBare, 'main')

  const root = join(tplDir, 'root')
  mkdirSync(root)
  git(root, 'init', '-q', '--template=', '-b', 'main')
  git(root, 'config', 'user.email', 'test@example.invalid')
  git(root, 'config', 'user.name', 'Test')
  git(root, 'config', 'gc.auto', '0')
  // `addProject` writes `.warmstart/` into the checkout; the add wizard keeps it out of git like this.
  mkdirSync(join(root, '.git', 'info'), { recursive: true })
  writeFileSync(join(root, '.git', 'info', 'exclude'), '.warmstart/\n')
  git(root, 'config', `url.${upBare.replaceAll('\\', '/')}.insteadOf`, UP_URL)
  git(root, 'config', `url.${forkBare.replaceAll('\\', '/')}.insteadOf`, FORK_URL)
  if (layout === 't897') {
    git(root, 'remote', 'add', 'origin', UP_URL)
    git(root, 'remote', 'add', 'fork', FORK_URL)
    git(root, 'fetch', '-q', 'origin')
    git(root, 'fetch', '-q', 'fork')
    git(root, 'checkout', '-q', '-B', 'main', '--track', 'origin/main')
  } else {
    git(root, 'remote', 'add', 'origin', FORK_URL)
    git(root, 'remote', 'add', 'upstream', UP_URL)
    git(root, 'fetch', '-q', 'origin')
    git(root, 'fetch', '-q', 'upstream')
    git(root, 'checkout', '-q', '-B', 'main', '--track', 'origin/main')
  }
  return { upBare, forkBare, root, base, forkOnly }
}

/**
 * An upstream with one commit, a fork of it carrying one fork-only commit, and a checkout whose
 * remotes are laid out as `layout` says. Cloned from a once-built template via `cpSync` (0 git spawns).
 */
function seed(layout: 't897' | 'home'): { root: string; upBare: string; forkBare: string; base: string; forkOnly: string } {
  const tpl = seedTemplates[layout] ?? (seedTemplates[layout] = buildSeedTemplate(layout))
  seq += 1
  const upBare = join(dir, `up${seq}.git`)
  const forkBare = join(dir, `fork${seq}.git`)
  const root = join(dir, `root${seq}`)
  cpSync(tpl.upBare, upBare, { recursive: true })
  cpSync(tpl.forkBare, forkBare, { recursive: true })
  cpSync(tpl.root, root, { recursive: true })
  const cfgPath = join(root, '.git', 'config')
  const tplUpFwd = tpl.upBare.replaceAll('\\', '/')
  const tplForkFwd = tpl.forkBare.replaceAll('\\', '/')
  const upFwd = upBare.replaceAll('\\', '/')
  const forkFwd = forkBare.replaceAll('\\', '/')
  const cfg = readFileSync(cfgPath, 'utf8')
    .replaceAll(tplUpFwd, upFwd)
    .replaceAll(tplForkFwd, forkFwd)
    .replaceAll(tpl.upBare.replaceAll('\\', '\\\\'), upBare.replaceAll('\\', '\\\\'))
    .replaceAll(tpl.forkBare.replaceAll('\\', '\\\\'), forkBare.replaceAll('\\', '\\\\'))
    .replaceAll(tpl.upBare, upBare)
    .replaceAll(tpl.forkBare, forkBare)
  writeFileSync(cfgPath, cfg)
  return { root, upBare, forkBare, base: tpl.base, forkOnly: tpl.forkOnly }
}

/** Fake `gh`: a permission for `repo view`, a URL for `pr create`, and every call recorded. */
function fakeGh(permission: string, prUrl = 'https://github.com/Upstream-Org/thing/pull/7'): string[][] {
  const calls: string[][] = []
  const realRun = spawn.run
  vi.spyOn(spawn, 'run').mockImplementation((async (cmd: unknown, args: unknown, ...rest: unknown[]) => {
    if (typeof cmd === 'string' && /gh(\.exe)?$/i.test(cmd)) {
      const a = args as string[]
      calls.push(a)
      if (a[0] === 'repo' && a[1] === 'view') return { stdout: `${permission}\n`, stderr: '' }
      return { stdout: `${prUrl}\n`, stderr: '' }
    }
    return (realRun as (...x: unknown[]) => unknown)(cmd, args, ...rest)
  }) as never)
  return calls
}

  function resetCaches(): void {
    vi.restoreAllMocks()
    repotrust.clearRepoTrustCache()
  }
  function teardown(): void {
    undoGh()
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true })
    } catch {
      // A held file handle on Windows is not a test failure.
    }
  }
  return { dir, db, projects, tasks, setup, upstream, repotrust, spawn, git, url, commitFile, seed, fakeGh, resetCaches, teardown }
}
