import { statSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { run } from './spawn.js'
import { spawnEnv, which } from './which.js'

const directGitBinaryCache = new Map<string, string>()

/** Clear cached direct Windows `git.exe` resolutions (tests only). */
export function clearDirectGitBinaryCacheForTest(): void {
  directGitBinaryCache.clear()
}

/**
 * On Windows, `C:\Program Files\Git\cmd\git.exe` is a wrapper shim that spawns the real
 * `mingw64\bin\git.exe` (or `clangarm64`/`mingw32`) child process on every invocation. Resolving
 * straight to the sibling binary halves spawn latency with zero behavioral change.
 */
export function resolveDirectGitBinary(resolved: string): string {
  if (process.platform !== 'win32') return resolved
  const cached = directGitBinaryCache.get(resolved)
  if (cached !== undefined) return cached
  let direct = resolved
  if (/[\\/]cmd[\\/]git\.exe$/i.test(resolved)) {
    const gitRoot = dirname(dirname(resolved))
    for (const arch of ['mingw64', 'clangarm64', 'mingw32']) {
      const candidate = join(gitRoot, arch, 'bin', 'git.exe')
      try {
        if (statSync(candidate).isFile()) {
          direct = candidate
          break
        }
      } catch {
        // Candidate missing or unreadable; keep checking.
      }
    }
  }
  directGitBinaryCache.set(resolved, direct)
  return direct
}

/**
 * The one way this daemon shells out to git.
 *
 * ⛔ **One runner, because four of them disagreed.** `landing.ts`, `review.ts`, `taskcommits.ts` and
 * `worktrees.ts` each carried a private `git(cwd, args)` — the same four lines, differing only in a
 * `maxBuffer` (8MB, 16MB, 64MB) nobody had chosen on purpose and in *how much whitespace they ate*.
 * Two called `.trim()` and two called `.replace(/\s+$/, '')`, which are not the same function: `trim`
 * removes **leading** whitespace too, and git has output where a leading space is data. `git status
 * --porcelain` reports an unstaged edit as `␣M file.ts`, so a `trim()` on that turns a modified file
 * into a renamed one and drops the first character of a filename off the front of a report. That
 * exact bug was found and fixed once in `worktrees.ts`; the other three copies were never told.
 *
 * ⚠️ **Trailing only, always.** Callers want the newline git puts at the end of everything gone, and
 * nothing else. Anything that genuinely wants the leading whitespace gone can say so at its own call
 * site, where the reason is visible.
 *
 * ⚠️ **One buffer, and it is the largest of the four.** The three sizes were a rough guess at the
 * output each caller expected, and the failure mode when the guess is low is `ENOBUFS` — a landing
 * that reports git as broken because a diff was big. 64MB costs nothing until it is used, and the
 * commands that could approach it (`git diff` over a whole branch) already ran under it.
 */
export const GIT_MAX_BUFFER = 64 * 1024 * 1024

/** Run git in `cwd` and return stdout with trailing whitespace removed. Throws if git does. */
export interface GitOptions { signal?: AbortSignal; timeout?: number }

export async function git(cwd: string, args: string[], options: GitOptions = {}): Promise<string> {
  const resolved = which('git')
  const binary = resolved ? resolveDirectGitBinary(resolved) : 'git'
  const { stdout } = await run(binary, args, {
    cwd,
    env: spawnEnv(),
    maxBuffer: GIT_MAX_BUFFER,
    windowsHide: true,
    ...options
  })
  return stdout.replace(/\s+$/, '')
}

/**
 * The same, answering `null` where git would have thrown.
 *
 * ⚠️ For questions whose *no* is an ordinary answer — `rev-parse` on a ref that does not exist, a
 * remote that is not configured. ⛔ Not a general error swallow: a caller that cannot tell "git said
 * no" from "git could not run" should use `git` and let the failure surface.
 */
export async function tryGit(cwd: string, args: string[], options: GitOptions = {}): Promise<string | null> {
  try {
    return await git(cwd, args, options)
  } catch (err) {
    if (options.signal?.aborted || (err as { killed?: boolean }).killed) throw err
    return null
  }
}

/**
 * A remote's URL **as configured** — before any `url.<base>.insteadOf` rewrite — or null when there
 * is no such remote.
 *
 * ⚠️ Not `git remote get-url`, which applies `insteadOf` and so answers with wherever the bytes go
 * rather than which repository the operator named. Whose repository a remote is (`repotrust.ts`) is
 * a question about the name.
 */
export async function remoteUrl(cwd: string, remote: string): Promise<string | null> {
  return tryGit(cwd, ['config', '--get', `remote.${remote}.url`])
}
