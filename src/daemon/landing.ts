import { createHash } from 'node:crypto'
import { existsSync } from 'node:fs'
import { resolve } from 'node:path'
import type {
  FinishPolicy,
  LandingProgress,
  LandingResult,
  LandingStrategyId,
  MessageEvent,
  Project,
  ResourceClaim,
  Task
} from '@shared/tasks.js'
import { TERMINAL_STATUSES } from '@shared/tasks.js'
import { sessionEnded } from '@shared/protocol.js'
import { landingBaseFor, landingStrategyIdFor } from './landingbase.js'
import { landingTargetFor, policyFor } from './projects.js'
import { claim, landResourceId, openClaims, release, upsertResource } from './resources.js'
import {
  addDependency,
  addMessage,
  getTask,
  mandateAllows,
  projectUsesGitBranches,
  recordLandedRange,
  setStatus,
  taskOfSession
} from './tasks.js'
import { getSession } from './sessions.js'
import { claimedByAnotherTask, landedCommits, recordTaskCommits } from './taskcommits.js'
import {
  commitsOnlyOn,
  landedRef,
  parkOtherHolders,
  parkPooledHolders,
  rescueAtTip,
  trunkHolder,
  workspaceOnBranch,
  workspaceState
} from './worktrees.js'
import { driverFor, gitDriver, type VcsDriver } from './vcs/index.js'
import { launchArgs, spawnEnv, which } from './which.js'
import { log } from './log.js'
import { git, tryGit } from './git.js'
import { errorMessage } from '@shared/errors.js'
import { gitHubSlug, parseGitHubRepo } from '@shared/github.js'
import { oneLine } from './threadline.js'
import { NO_COMMITS_HOLD, noCommitsReason } from './finish.js'
import * as spawn from './spawn.js'
import { stripAnsi } from './stream.js'
import { emit } from './events.js'
import { beginLanding, endLanding, isTaskLanding, updateLandingProgress } from './landingstate.js'
import { pullRequestUrlIn, recordPullRequestDelivery } from './deliveries.js'
import { requestPullRequestSummary } from './controller.js'
import * as repotrust from './repotrust.js'

// ⛔ Re-exported, not redefined: every existing caller keeps one import site and one answer.
export { landingBaseFor }

/**
 * Landing: what happens to a task's branch when the work is done.
 *
 * A **strategy interface**, not a branch in the code, because different projects genuinely want
 * different flows and the tool should not have an opinion about which. v1 ships `auto-land`;
 * `leave-branch` is the fallback everything degrades to; `pull-request` slots in later without the
 * scheduler, the workspace pool or the task model changing.
 *
 * ⛔ **Landing is serialised per project.** Three workspaces finishing at once would each rebase onto
 * an `origin/main` the other two are about to move, and the second and third would race. So landing
 * takes an exclusive `land:<project>` resource - which is not a special case, it is §10 doing exactly
 * what it exists for.
 */

export interface LandingContext {
  project: Project
  task: Task
  workspacePath: string
  branch: string
  /**
   * The **resolved** finish policy, which is what chooses the strategy.
   *
   * ⛔ Not the project's `landing.strategy`. That field is the pre-2026-08-28 spelling and
   * `strategyFor` still read it, so the policy resolved task > project > fleet and the strategy that
   * actually ran were two different answers to one question - a project with `finish: 'pull-request'`
   * and no `strategy` would have had its trunk pushed. The policy decides; the legacy field is a
   * fallback for `custom` only.
   */
  policy?: FinishPolicy
  /**
   * Land, but write nothing to the thread and move nothing about the task.
   *
   * ⛔ **For the one caller whose task must come out the far side unchanged: a conversation
   * landing.** Every other path into `landTask` is a task *finishing*, so posting the outcome and
   * resting a failure at `awaiting_human` is exactly right. A conversation is still open — the
   * person is still typing, the run may still be blocked on the tool call that asked for this — and
   * a refusal that parked the task or a success that posted its own headline would both end the
   * conversation by a side door.
   *
   * ⚠️ It suppresses the *reporting*, never the bar. Every check still runs, `task_commits` is still
   * written, and the message this would have posted comes back as `LandingResult.message` so the
   * caller can say the same things under its own headline.
   */
  quiet?: boolean
  /**
   * Where the target stood when a **trunk** task's run began (`Run.trunkShaBefore`), so the landing
   * can name the commits that run made. ⚠️ Only the `trunk` strategy reads it; null records the tip.
   */
  trunkBase?: string | null
  /**
   * The caller is **not** giving this workspace back, so an untracked file in it is not at risk.
   *
   * ⛔ **The clean-tree gate exists to protect work the landing would walk away from**, and a
   * conversation landing walks away from nothing: it keeps the tree, keeps the session standing in
   * it, and cuts the next numbered branch there. ⭐ Measured 2026-09-20 in a scratch repository: a
   * rebase with untracked files present succeeds and leaves every one of them exactly where it was,
   * while a rebase with a *tracked* modification refuses outright — *"cannot rebase: You have
   * unstaged changes"*. So the two halves of `git status --porcelain` are not one fact, and this
   * flag reads only the half that can actually break a landing.
   *
   * ⛔ **Never set on a finish.** A task that completes releases its workspace to the pool, and
   * there the untracked half is exactly the work the gate is guarding.
   *
   * ⚠️ t581: two untracked backup directories the operator had *asked* the agent to create left
   * t578 unable to land at all — Commit re-asked for a commit that had already happened, and the
   * Land button was never drawn because the tree was not pristine.
   */
  keepsWorkspace?: boolean
  /** When landing under pull-request: public-safe PR title provided by caller/tool (t847). */
  prTitle?: string | null
  /** When landing under pull-request: public-safe PR body/description provided by caller/tool (t847). */
  prBody?: string | null
}

export interface LandingStrategy {
  id: LandingStrategyId
  canLand(ctx: LandingContext): Promise<{ ok: boolean; reason?: string; trunkBusy?: boolean }>
  land(ctx: LandingContext): Promise<LandingResult>
}


export async function hasRemote(cwd: string): Promise<boolean> {
  try {
    await git(cwd, ['remote', 'get-url', 'origin'])
    return true
  } catch {
    return false
  }
}

/**
 * The sentence an instruction needs when the landing's base is a **local** ref that its remote
 * namesake is behind — and nothing when it is not.
 *
 * ⛔ **Naming the right ref is not the same as stopping an agent reaching for the wrong one.**
 * `origin/main` is the ref every agent has been trained to rebase onto, and under
 * `commit-and-merge` — the fleet default, which merges locally and never pushes — it is the one
 * ref that is guaranteed to be stale. ⭐ Measured on t578 (inkland), 2026-09-20: local `main` stood
 * **9 commits ahead of `origin/main`**, including a merge of this very conversation's earlier work,
 * so a branch rebased onto `origin/main` re-applied changes the target already had and conflicted
 * on every one of them.
 *
 * ⚠️ Silent unless it has something measured to say: no remote, no such remote branch, or a
 * remote that is level or ahead all return `''`, so an instruction never carries a warning about a
 * gap that is not there.
 */
export async function localBaseNote(cwd: string, base: string): Promise<string> {
  if (base.startsWith('origin/')) return ''
  const remote = `origin/${base}`
  const ahead = await tryGit(cwd, ['rev-list', '--count', `${remote}..${base}`])
  const count = Number((ahead ?? '').trim())
  if (!Number.isFinite(count) || count <= 0) return ''
  return (
    `⛔ Rebase onto \`${base}\`, the local ref, and **not** onto \`${remote}\`: this project lands ` +
    `by merging into the local \`${base}\`, which is ${count} commit${count === 1 ? '' : 's'} ahead of ` +
    `\`${remote}\` right now. A branch rebased onto \`${remote}\` will fail the landing again with the ` +
    'same conflict. '
  )
}

/**
 * ⚠️ One sentence, five strategies. It is matched by `resolveRetryCauses`, so a private rewording
 * in one strategy would quietly take that strategy off the Resolve & retry path.
 */
const UNCOMMITTED_REASON = 'the workspace has uncommitted changes'

/**
 * The half of `git status --porcelain` that can stop a landing, for this caller.
 *
 * ⛔ **`--porcelain` uses leading whitespace as data** (AGENTS.md), so the untracked lines are
 * matched on their own two-character code at column 0 — ` M x` is a tracked modification and
 * `?? x` is not, and trimming first would lose the difference.
 *
 * ⚠️ `keepsWorkspace` off is the old behaviour byte for byte: every line counts.
 */
function requireDriver(project: Project): VcsDriver {
  const driver = driverFor(project)
  if (!driver) throw new Error('project is not a git repository')
  return driver
}

async function resolveBranchTip(cwd: string, branch: string): Promise<string> {
  return (
    (await revParse(cwd, `refs/heads/${branch}`)) ??
    (await revParse(cwd, branch)) ??
    (await git(cwd, ['rev-parse', 'HEAD']))
  )
}

async function storedConflictRefusal(ctx: LandingContext): Promise<{ ok: false; reason: string } | null> {
  const driver = driverFor(ctx.project)
  if (!driver?.capabilities.storedConflicts) return null
  const rev = ctx.branch || landingTargetFor(ctx.task, ctx.project)
  if (await driver.hasConflicts(ctx.workspacePath, rev)) {
    const paths = await driver.conflictedPaths(ctx.workspacePath, rev)
    const suffix = paths.length > 0 ? ` (${paths.join(', ')})` : ''
    return {
      ok: false,
      reason: `\`${rev}\` has unresolved stored conflicts${suffix} — resolve them before landing`
    }
  }
  return null
}

async function treeBlocksLanding(ctx: LandingContext): Promise<boolean> {
  return requireDriver(ctx.project).hasUncommittedChanges(ctx.workspacePath, {
    ignoreUntracked: ctx.keepsWorkspace
  })
}

async function tipIsRescue(cwd: string, project?: Project): Promise<boolean> {
  return (await rescueAtTip(cwd, project)) !== null
}

/**
 * Stashes this repository is holding that were taken off **this** branch.
 *
 * ⛔ **A clean workspace is not evidence the work was done.** `rescueDirt` moves an interrupted run's
 * uncommitted work out of the way, and when HEAD is detached it can only stash it — which leaves
 * behind precisely the state the "nothing to land" verdict reads as *the task answered a question and
 * changed no file*: a clean tree and a branch with no commits. t91 and t92 (2026-09-01) were that
 * shape, and the whole afternoon's work was in `git stash list` while the pipeline called it done.
 *
 * ⚠️ Attributed by branch, not counted globally. `WorkspaceState.stashes` is a repository-wide number
 * — every pool member reports the same list — and blocking a finish on a stash some other task left
 * behind would make the count of unrelated leftovers decide whether this task can complete. Git's own
 * `On <branch>:` prefix is what ties an entry to the run that made it.
 *
 * ⚠️ Never throws: a repository that cannot answer reports nothing rather than blocking a finish.
 */
export async function stashesFrom(cwd: string, branch: string): Promise<number> {
  try {
    return (await git(cwd, ['stash', 'list', '--format=%gs']))
      .split(/\r?\n/)
      .filter((line) => line.startsWith(`On ${branch}:`) || line.startsWith(`WIP on ${branch}:`))
      .length
  } catch {
    return 0
  }
}

/** Said the same way by every strategy that would put this branch somewhere it cannot be taken back. */
const RESCUE_TIP_REASON =
  'the branch tip is uncommitted work rescued from an interrupted run, and nothing has been ' +
  'finished on top of it'

// ---------------------------------------------------------------------------- will it rebase?

/**
 * Whether this branch would rebase onto its target, asked **without touching anything**.
 *
 * ⭐ **The point of asking early.** Until 2026-08-30 a conflict was discovered inside `landTask`,
 * which is after `decideFinish` has already chosen `land` — so the one path that can hand a problem
 * back to the live conversation had been passed two branches earlier, and the conflict became a
 * dead-end `awaiting_human` instead. Measured on t39 and t43: both were cut from an older trunk,
 * neither was ever rebased while it ran, and both had to be resolved by hand.
 *
 * ⛔ `git merge-tree --write-tree` merges **in memory**: it writes objects, never the index or the
 * working tree, and exits non-zero with the conflicted paths on stdout. So this is safe to ask at
 * any moment, including while an agent is still working in the same workspace. Requires git ≥ 2.38;
 * measured against 2.54.0 on 2026-08-30.
 *
 * ⚠️ Returns `null` for *no reading* — not for "it is clean". A missing target, a git too old, a
 * repository that cannot be fetched. `decideFinish` treats null the way it treats a null `trunk`:
 * unknown is not innocence, but it is not evidence either, so it declines to fire.
 */
export interface MergeReading {
  /** What it was compared against — `origin/main`, or `main` on a project with no remote. */
  base: string
  clean: boolean
  /** Paths git reported as conflicting. Empty when `clean`. */
  conflictedPaths: string[]
  /**
   * A rebase this tool started and nobody finished.
   *
   * ⛔ Read *first* by `decideFinish`, because a conflicted working tree otherwise reads as
   * ordinary uncommitted work and gets the wrong sentence entirely.
   */
  rebaseInProgress: boolean
}

/** Is the workspace sitting in the middle of a rebase right now? */
async function rebaseInProgress(cwd: string): Promise<boolean> {
  try {
    const dir = await git(cwd, ['rev-parse', '--git-path', 'rebase-merge'])
    const apply = await git(cwd, ['rev-parse', '--git-path', 'rebase-apply'])
    return existsSync(resolve(cwd, dir)) || existsSync(resolve(cwd, apply))
  } catch {
    return false
  }
}

export async function readMergeability(
  project: Project,
  workspacePath: string,
  branch: string,
  policy?: FinishPolicy,
  task?: Pick<Task, 'landingTarget'> | null
): Promise<MergeReading | null> {
  const target = landingTargetFor(task, project)
  const driver = driverFor(project) ?? gitDriver
  try {
    if (driver.capabilities.storedConflicts) {
      if (await driver.hasConflicts(workspacePath, branch)) {
        return {
          base: target,
          clean: false,
          conflictedPaths: await driver.conflictedPaths(workspacePath, branch),
          rebaseInProgress: false
        }
      }
    } else if (await rebaseInProgress(workspacePath)) {
      return {
        base: target,
        clean: false,
        conflictedPaths: await conflictedPaths(workspacePath, project),
        rebaseInProgress: true
      }
    }
    const remote = await hasRemote(workspacePath)
    // ⚠️ Fetch first or this answers about a target from whenever the workspace was last updated,
    // which is the staleness that caused the conflict in the first place.
    if (remote) await driver.fetch(workspacePath, 'origin', undefined, { prune: true })
    // ⛛ Through `landingBaseFor`, so this asks about the ref the landing will really use. Reading
    // `origin/<target>` under a policy that rebases onto the local one is how t59 was told a
    // conflicted branch was clean.
    const base = landingBaseFor(project, policy, remote, task)
    // Both sides must resolve; a target that does not exist yet is no reading rather than a conflict.
    await git(workspacePath, ['rev-parse', '--verify', `${base}^{commit}`])
    try {
      await git(workspacePath, ['merge-tree', '--write-tree', base, branch])
      return { base, clean: true, conflictedPaths: [], rebaseInProgress: false }
    } catch (err) {
      // ⚠️ Non-zero is *conflicted*, which is an answer. It is also how git reports a bad argument,
      // so the paths are parsed out rather than the exit code trusted on its own.
      // ⚠️ `execFile` hangs the child's stdout off the error; typed loosely, so it is narrowed to a
      // string here rather than stringified blind.
      const raw = err instanceof Error && 'stdout' in err ? (err as { stdout?: unknown }).stdout : ''
      const out = typeof raw === 'string' ? raw : ''
      const paths = parseMergeTreeConflicts(out)
      if (paths.length === 0) {
        log.debug(`merge-tree gave no conflicted paths for ${branch}; treating as no reading`)
        return null
      }
      return { base, clean: false, conflictedPaths: paths, rebaseInProgress: false }
    }
  } catch (err) {
    log.debug(`could not read mergeability for ${branch}:`, err)
    return null
  }
}

/**
 * The conflicted paths out of `merge-tree`'s report.
 *
 * ⭐ **Read from the unmerged-index block, not from the prose.** The output has two halves: an oid,
 * then one `<mode> <oid> <stage>\t<path>` line per conflicted stage, then a blank line, then
 * human-readable messages. The first half is machine-readable by design and names every conflicted
 * path exactly; the second is English that varies by conflict type — `Merge conflict in x`,
 * `x deleted in A and modified in B`, rename pairs — and parsing it was a guess. Captured verbatim
 * in `__fixtures__/git-merge-tree-conflict.txt` (git 2.54.0, 2026-08-30).
 *
 * ⚠️ A path appears once per stage (1 = base, 2 = ours, 3 = theirs), so three lines are one file.
 * Deduplicated and sorted, because this list is read aloud to an agent.
 */
export function parseMergeTreeConflicts(stdout: string): string[] {
  const paths = new Set<string>()
  for (const line of stdout.split('\n')) {
    const clean = line.replace(/\r$/, '')
    // ⛔ Stop at the blank line. Everything past it is prose, and a filename in a sentence is not a
    // filename we can trust.
    if (clean === '') break
    const m = clean.match(/^\d{6} [0-9a-f]{40,64} [123]\t(.+)$/)
    if (m?.[1]) paths.add(m[1])
  }
  return [...paths].sort()
}

/** Paths git has marked unmerged in the index. */
async function conflictedPaths(cwd: string, project?: Project, rev?: string): Promise<string[]> {
  return ((project ? driverFor(project) : null) ?? gitDriver).conflictedPaths(cwd, rev)
}

/**
 * Start the rebase and **leave it conflicted** for the agent to finish.
 */
export async function beginConflictResolution(
  workspacePath: string,
  base: string,
  project?: Project,
  branch?: string
): Promise<{ resolved: boolean; paths: string[] }> {
  const driver = (project ? driverFor(project) : null) ?? gitDriver
  if (driver.capabilities.storedConflicts) {
    const rev = branch ?? (await driver.currentBranch(workspacePath)) ?? '@'
    if (await driver.hasConflicts(workspacePath, rev)) {
      return { resolved: false, paths: await driver.conflictedPaths(workspacePath, rev) }
    }
    const res = await driver.rebaseBranch(workspacePath, rev, base, { keepOnConflict: true })
    if (res.ok) return { resolved: true, paths: [] }
    return {
      resolved: false,
      paths: res.conflictedPaths ?? (await driver.conflictedPaths(workspacePath, rev))
    }
  }
  try {
    await git(workspacePath, ['rebase', base])
    return { resolved: true, paths: [] }
  } catch {
    return { resolved: false, paths: await conflictedPaths(workspacePath, project) }
  }
}

/** Undo `beginConflictResolution`, so the workspace can be parked again. Safe to call blind. */
export async function abortRebase(workspacePath: string, project?: Project): Promise<void> {
  await ((project ? driverFor(project) : null) ?? gitDriver).abortRebase(workspacePath)
}

/**
 * Retire a task branch whose commits are all accounted for.
 *
 * ⛔ **Only ever called where the caller has just proved the branch carries nothing that is not
 * already in the base** — `rev-list --count base..branch === 0`, or a push that has just put every
 * one of its commits there. That proof is the whole licence to use `-D`: there is no unmerged work
 * to lose, only a name.
 *
 * ⚠️ Detaches at the current commit rather than at the base, so nothing in the working tree moves.
 * Detaching at the base would *also* free the name, and would silently change the files under an
 * agent that is still looking at them.
 *
 * ⚠️ Returns `false` instead of throwing, because every reason this fails is somebody else's
 * business: another worktree still holds the branch, or the workspace has been taken away. A branch
 * that outlives its task is untidy; a finish that reports failure because of it is wrong.
 */
/**
 * Resolve a ref to a full SHA, or `null` when it does not resolve.
 *
 * ⚠️ Null rather than a throw, and every caller treats it as *"this landing recorded no reviewable
 * range"*. Failing a landing that otherwise worked because a bookkeeping read did not is the wrong
 * trade: the work is on the trunk either way, and the review that cannot be run later refuses on
 * its own terms with a sentence saying why.
 */
async function revParse(cwd: string, ref: string): Promise<string | null> {
  try {
    return await git(cwd, ['rev-parse', `${ref}^{commit}`])
  } catch {
    return null
  }
}

/** The commit two refs diverged from. Same null-not-throw contract as `revParse`. */
async function mergeBase(cwd: string, a: string, b: string): Promise<string | null> {
  try {
    return await git(cwd, ['merge-base', a, b])
  } catch {
    return null
  }
}

/** Two full or abbreviated shas naming the same commit. */
function sameCommit(a: string, b: string): boolean {
  const x = a.toLowerCase()
  const y = b.toLowerCase()
  return x.length >= 7 && y.length >= 7 && (x.startsWith(y) || y.startsWith(x))
}

async function retireBranch(cwd: string, branch: string, project?: Project): Promise<boolean> {
  if (!project) return await gitDriver.retireBranch(cwd, { root: cwd } as Project, branch)
  return await requireDriver(project).retireBranch(cwd, project, branch)
}

/**
 * The tail of every finish that lands nothing: retire the branch, and say what became of it.
 *
 * ⛔ **Two callers, one rule, because the rule was applied in one place and needed in both.** The
 * `landTask` early return had it; `decideFinish`'s `nothing-to-land` verdict goes straight to
 * `completed` without ever calling `landTask`, so it did not. Measured 2026-08-29: once `landedRef`
 * made an agent-pushed branch legible as finished, *that* became the path every such task takes, and
 * the stranded branch went from occasional to one per task.
 *
 * ⚠️ The caller owes the proof. Both have it — a `rev-list` count of zero against `base` — and
 * neither should be re-deriving it here, where the result would be a third opinion on a question that
 * already has an authoritative answer.
 *
 * ⚠️ `note` is empty rather than an apology when the branch could not be retired. A branch another
 * worktree still holds is untidy, not a failure, and saying so in a finish message would spend the
 * operator's attention on something that costs them nothing.
 */
export async function finishWithoutLanding(
  workspacePath: string,
  branch: string,
  base: string,
  project?: Project
): Promise<{ deleted: boolean; note: string }> {
  const deleted = await retireBranch(workspacePath, branch, project)
  return {
    deleted,
    note: deleted
      ? ` The branch has been deleted; continuing this task cuts a fresh \`${branch}\` from ` +
        `\`${base}\`, so it starts from the work that landed rather than from behind it.`
      : ''
  }
}

/**
 * Delete a task's branch when a person has accepted a finish that left nothing on it.
 *
 * ⭐ **Complete on an empty branch is a decision, and it is the one the empty commit guard asks for**
 * (t734). The guard holds a task whose agent made no commits — rightly, since that is also the shape
 * of work that went somewhere else — and the operator accepts it with Complete. Before this the
 * branch then stayed under Loose ends for ever, and a later reply resumed on a branch cut from a trunk
 * that had since moved. Retired here, the next reply cuts a fresh one from where the trunk is now.
 *
 * ⛔ **Only a branch that holds nothing**: no commit on neither the local target nor its remote
 * (`commitsOnlyOn`), no stash taken off it, and no uncommitted file in whichever pool member has it
 * checked out. Any one of those is work, and this deletes names, never work. A trunk task has no
 * branch of its own and is never asked. ⚠️ Never throws; a branch it cannot prove empty is kept, and
 * the log says which proof failed — a branch kept here is retired later by `retireSettledBranches`.
 */
export async function retireEmptyBranch(
  project: Project,
  branch: string,
  target: string
): Promise<boolean> {
  if (!projectUsesGitBranches(project) || branch === target) return false
  const driver = requireDriver(project)
  const kept = (why: string): false => {
    log.info(`kept ${branch}: ${why}`)
    return false
  }
  try {
    if (!(await tryGit(project.root, ['rev-parse', '--verify', '--quiet', `refs/heads/${branch}`]))) return false
    const ahead = await commitsOnlyOn(project.root, branch, target, [], undefined, project)
    if (ahead !== 0) return kept(`it carries ${ahead} commit(s) the trunk does not have`)
    const stashes = await stashesFrom(project.root, branch)
    if (stashes > 0) return kept(`${stashes} stash(es) were taken off it`)
    const holder = await workspaceOnBranch(project, branch, target)
    if (holder) {
      const loose = holder.dirtyFiles.length + holder.untrackedFiles.length
      if (loose > 0) return kept(`${holder.path} has it checked out with ${loose} uncommitted file(s)`)
      return await retireBranch(holder.path, branch, project)
    }
    // ⚠️ The operator's own checkout is never switched: a trunk sitting on a task branch is theirs.
    if ((await driver.trunkBranch(project.root, branch).catch(() => null)) === branch) {
      return kept('the project checkout itself has it checked out')
    }
    return await driver.retireBranch(project.root, project, branch)
  } catch (err) {
    log.warn(`could not retire the empty branch ${branch}: ${errorMessage(err)}`)
    return false
  }
}

/**
 * Say where the work actually is.
 *
 * ⚠️ This used to be one sentence — "The branch `x` is intact" — and on 2026-08-26 it was true and
 * useless at the same time. The branch existed, pointed at the base commit, and contained none of
 * the change; the only copy was an uncommitted file in a **pooled** workspace that the next dispatch
 * would have switched out from under. A branch name is not a location. A person reading this needs
 * to know whether their work survived and where to go and look for it.
 */
async function whereTheWorkIs(
  cwd: string,
  branch: string,
  target: string,
  project?: Project
): Promise<string> {
  const state = await workspaceState(cwd, target, project)
  const dirty = [...state.dirtyFiles, ...state.untrackedFiles]
  // ⛔ Not on a remote **and** not on the local target (t697). t691's notice said *"4 commit(s)"*
  // for a branch one commit ahead of `main`: local `main` was 3 unpushed commits ahead of
  // `origin/main`, and those read as the task's own — as if the branch had been cut from behind.
  const driver = (project ? driverFor(project) : null) ?? gitDriver
  let carriedCount: number
  if (!driver.capabilities.storedConflicts) {
    const carriedOn = async (exclude: string[]): Promise<string[]> =>
      (await git(cwd, ['log', '--oneline', branch, '--not', '--remotes', ...exclude, '--']))
        .split('\n')
        .filter(Boolean)
    carriedCount = (await carriedOn([target]).catch(() => carriedOn([]))).length
  } else {
    carriedCount = await commitsOnlyOn(cwd, branch, target, [], undefined, project).catch(() => 0)
  }

  if (dirty.length === 0) {
    return carriedCount > 0
      ? `${carriedCount} commit(s) are on \`${branch}\`, which is intact.`
      : `⚠️ Nothing was committed and nothing is uncommitted — \`${branch}\` holds no work.`
  }

  const named = dirty.slice(0, 5).join(', ')
  const more = dirty.length > 5 ? `, +${dirty.length - 5} more` : ''
  const alsoCommitted =
    carriedCount > 0
      ? ` \`${branch}\` does hold ${carriedCount} earlier commit(s).`
      : ` \`${branch}\` holds no commits.`

  return (
    `⚠️ ${dirty.length} file(s) are **uncommitted** in \`${cwd}\` (${named}${more}) and are NOT on ` +
    `\`${branch}\`.${alsoCommitted} That workspace is pooled and will be reused, so commit or copy ` +
    `the work out before dispatching anything else.`
  )
}

/**
 * How many commits this branch carries that the landing target does not.
 *
 * ⛔ Asked **before** anything is landed, because zero is a completely different situation from one.
 * Measured on this machine 2026-08-27: a question-only task - "how long does the quota take to show
 * up?" - was answered, changed no file, and was then reported as *"Landed as a166a6a onto main"*.
 * Every step had succeeded: the workspace was clean, the rebase was a no-op, the checks passed, the
 * push moved nothing, and `rev-parse HEAD` dutifully returned the commit that was already there. A
 * pipeline of correct steps produced a sentence that was false.
 *
 * ⚠️ Counted against the **target**, not against `--remotes`. A branch can be ahead of every remote
 * and still carry nothing new for `main`.
 */
async function commitsAhead(cwd: string, branch: string, base: string): Promise<number | null> {
  try {
    return Number.parseInt(await git(cwd, ['rev-list', '--count', `${base}..${branch}`]), 10) || 0
  } catch {
    // An unknown base is not proof of an empty branch, and guessing here would silently skip landing
    // real work. Unknown means "carry on and let the strategy decide".
    return null
  }
}

const MAX_CHECK_CACHE_ENTRIES = 64
const CHECK_CACHE_TTL_MS = 30 * 60 * 1000

interface CachedCheckEntry {
  result: { ok: true; output: string; passed: number }
  cachedAt: number
}

const checkResultCache = new Map<string, CachedCheckEntry>()

/** Clear the in-memory Tree-SHA passing-check cache (used by tests). */
export function clearCheckCache(): void {
  checkResultCache.clear()
}

async function readCheckCacheKey(
  project: Project,
  cwd: string,
  stages: string[][],
  env: Record<string, string | number>
): Promise<string | null> {
  if (project.vcs !== 'git') return null
  const status = await tryGit(cwd, ['status', '--porcelain'])
  if (status === null || status.length > 0) return null
  const treeSha = await tryGit(cwd, ['rev-parse', 'HEAD^{tree}'])
  if (!treeSha) return null
  const sortedEnv = Object.entries(env).sort(([a], [b]) => a.localeCompare(b))
  return createHash('sha256')
    .update(JSON.stringify({ projectId: project.id, treeSha, stages, env: sortedEnv }))
    .digest('hex')
}

function getCachedCheckResult(key: string): { ok: true; output: string; passed: number } | null {
  const entry = checkResultCache.get(key)
  if (!entry) return null
  if (Date.now() - entry.cachedAt > CHECK_CACHE_TTL_MS) {
    checkResultCache.delete(key)
    return null
  }
  // Touch LRU order.
  checkResultCache.delete(key)
  checkResultCache.set(key, entry)
  return entry.result
}

function setCachedCheckResult(
  key: string,
  result: { ok: true; output: string; passed: number }
): void {
  if (checkResultCache.has(key)) checkResultCache.delete(key)
  while (checkResultCache.size >= MAX_CHECK_CACHE_ENTRIES) {
    const oldest = checkResultCache.keys().next().value
    if (oldest === undefined) break
    checkResultCache.delete(oldest)
  }
  checkResultCache.set(key, { result, cachedAt: Date.now() })
}

/**
 * Run the project's own checks. A project that declares none has consented to landing unchecked.
 *
 * ⚠️ `passed` is how many commands were run **and** succeeded, and it is what the landing message
 * turns into the word *verified*. ⛔ Zero commands is `passed: 0` and never a clean bill: an empty
 * check list is the state every project starts in, and a message calling that verified would be
 * making a claim nobody measured.
 */
export const SLOW_LANDING_CHECKS_WARN_MS = 60_000

/**
 * Format an actionable warning when landing verification checks exceed `warnMs` (default 60s).
 * Returns `null` when checks finished under the threshold.
 */
export function formatSlowLandingChecksWarning(
  elapsedMs: number,
  commands: Array<{ command: string; elapsedMs: number }>,
  warnMs = SLOW_LANDING_CHECKS_WARN_MS
): string | null {
  if (warnMs <= 0 || elapsedMs < warnMs) return null
  const elapsedSec = (elapsedMs / 1000).toFixed(1)
  const warnSec = Math.round(warnMs / 1000)
  const slowest = [...commands]
    .filter((c) => c.elapsedMs > 0)
    .sort((a, b) => b.elapsedMs - a.elapsedMs)[0]
  const detail = slowest
    ? ` Slowest check: \`${slowest.command}\` (${(slowest.elapsedMs / 1000).toFixed(1)}s).`
    : ''
  return (
    `WARNING: landing verification checks took ${elapsedSec}s (target <${warnSec}s, worst-case <120s).${detail} ` +
    `Action item: optimize the check commands to bring landing verification back under ${warnSec}s.`
  )
}

async function runChecks(
  project: Project,
  cwd: string,
  task?: Pick<Task, 'id' | 'seq'>
): Promise<{ ok: boolean; output: string; passed: number; slowWarning?: string }> {
  const policy = policyFor(project)
  if (policy.checkStages.length === 0) return { ok: true, output: '', passed: 0 }
  const cacheKey = await readCheckCacheKey(project, cwd, policy.checkStages, policy.env)
  if (cacheKey) {
    const cached = getCachedCheckResult(cacheKey)
    if (cached) {
      log.info(`${project.name}: checks hit Tree-SHA cache`)
      return cached
    }
  }
  const waitingOn = checksInFlight
  let done!: () => void
  checksInFlight = new Promise<void>((resolve) => (done = resolve))
  const ahead = checkQueue.length + (activeCheckHolder ? 1 : 0)
  if (ahead > 0) log.info(`${project.name}: checks queued behind ${ahead} other landing(s)' checks`)
  const waiter: CheckWaiter = {
    taskId: task?.id,
    projectName: project.name,
    taskSeq: task?.seq,
    queuedAt: Date.now()
  }
  checkQueue.push(waiter)
  if (ahead > 0) broadcastCheckQueue()
  try {
    await waitingOn
    removeCheckWaiter(waiter)
    activeCheckHolder = { projectName: project.name, taskSeq: task?.seq }
    broadcastCheckQueue()
    return await runChecksNow(project, cwd, task)
  } finally {
    removeCheckWaiter(waiter)
    activeCheckHolder = null
    broadcastCheckQueue()
    done()
  }
}

export const DEFAULT_CHECK_TIMEOUT_MS = 30 * 60 * 1000
let checkTimeoutMs = DEFAULT_CHECK_TIMEOUT_MS

export function setCheckTimeoutForTests(ms: number | null): void {
  checkTimeoutMs = ms ?? DEFAULT_CHECK_TIMEOUT_MS
}

interface CheckWaiter {
  taskId?: string
  projectName: string
  taskSeq?: number
  queuedAt: number
}

interface CheckHolder {
  projectName: string
  taskSeq?: number
  command?: string
}

function setLandingProgress(taskId: string | undefined, progress: LandingProgress): void {
  if (!taskId || !isTaskLanding(taskId)) return
  updateLandingProgress(taskId, progress)
  const task = getTask(taskId)
  if (task) emit({ type: 'task.changed', task })
}

/**
 * ⛔ **One landing's checks at a time on this machine, across every project** (t697, 2026-09-25).
 * t691's checks ran beside t694's (another project, `npm run test` too) and six git-heavy L1 tests
 * timed out at 15s; the same branch had passed the whole suite alone minutes earlier. Reproduced
 * the same day: two copies of this repo's L1 started together failed 4 tests each, all
 * `Test timed out in 15000ms` in `basesync`/`mergebranch`/`worktrees`; alone, 3,976 passed in
 * 101s. The per-project `land:<project>` resource does not cover it — the contended resource is
 * the machine. A red check costs an agent run to "fix"; a queued one costs minutes.
 */
let checksInFlight: Promise<void> = Promise.resolve()
let activeCheckHolder: CheckHolder | null = null
const checkQueue: CheckWaiter[] = []

function removeCheckWaiter(waiter: CheckWaiter): void {
  const idx = checkQueue.indexOf(waiter)
  if (idx >= 0) checkQueue.splice(idx, 1)
}

function broadcastCheckQueue(): void {
  for (let i = 0; i < checkQueue.length; i += 1) {
    const waiter = checkQueue[i]
    if (!waiter) continue
    setLandingProgress(waiter.taskId, {
      phase: 'queued_checks',
      startedAt: waiter.queuedAt,
      queuedBehind: i + 1,
      activeProject: activeCheckHolder?.projectName,
      activeTaskSeq: activeCheckHolder?.taskSeq,
      activeCommand: activeCheckHolder?.command
    })
  }
}

async function runChecksNow(
  project: Project,
  cwd: string,
  task?: Pick<Task, 'id' | 'seq'>
): Promise<{ ok: boolean; output: string; passed: number; slowWarning?: string }> {
  const policy = policyFor(project)
  const stages = policy.checkStages
  if (stages.length === 0) return { ok: true, output: '', passed: 0 }

  // Re-check after acquiring the queue slot in case an earlier queued landing cached this tree.
  const cacheKey = await readCheckCacheKey(project, cwd, stages, policy.env)
  if (cacheKey) {
    const cached = getCachedCheckResult(cacheKey)
    if (cached) {
      log.info(`${project.name}: checks hit Tree-SHA cache after queue wait`)
      return cached
    }
  }

  let output = ''
  let passed = 0
  const runStartedAt = Date.now()
  const commandTimings: Array<{ command: string; elapsedMs: number }> = []
  const totalSteps = stages.reduce((sum, stage) => sum + stage.length, 0)
  let stepOffset = 0
  // ⛔ **No colour, asked for twice.** A check's output is read by a person in the thread and by an
  // agent in the retry instruction, and both got vitest's escape codes verbatim — `←[31m←[1m FAIL`
  // in the chat, and on the way to the agent a sixth of the 2,000 characters it was allowed were
  // colour bytes (t344/t347, 2026-09-11). `NO_COLOR`/`FORCE_COLOR=0` is the convention most tools
  // honour, and `stripAnsi` catches the ones that do not. Nothing here reads a colour to decide
  // anything; see `stripAnsi`.
  // GUI launches commonly inherit only the system PATH. Use spawnEnv() so checks can find
  // Homebrew/local Node, npm, and other project tools.
  const env: Record<string, string> = { ...spawnEnv(), NO_COLOR: '1', FORCE_COLOR: '0' }
  for (const [k, v] of Object.entries(policy.env)) {
    env[k] = String(v)
  }
  for (const stage of stages) {
    const step = stepOffset + 1
    stepOffset += stage.length
    const stageLabel = stage.join(' && ')
    if (activeCheckHolder) activeCheckHolder.command = stageLabel
    setLandingProgress(task?.id, {
      phase: 'running_checks',
      startedAt: Date.now(),
      command: stageLabel,
      step,
      totalSteps
    })
    broadcastCheckQueue()
    const outcomes = await Promise.all(
      stage.map(async (command) => {
        const startedAt = Date.now()
        try {
          const result = await spawn.runShellCommand(command, {
            cwd,
            env,
            maxBuffer: 8 * 1024 * 1024,
            timeout: checkTimeoutMs
          })
          const elapsedMs = Date.now() - startedAt
          log.info(`${project.name}: check "${command}" passed in ${elapsedMs}ms`)
          return {
            ok: true as const,
            command,
            elapsedMs,
            segment: `$ ${command}\n${stripAnsi(result.stdout)}${stripAnsi(result.stderr)}\n`
          }
        } catch (err) {
          const elapsedMs = Date.now() - startedAt
          const e = err as { stdout?: string; stderr?: string; message?: string }
          log.info(`${project.name}: check "${command}" failed in ${elapsedMs}ms`)
          return {
            ok: false as const,
            command,
            elapsedMs,
            segment: `$ ${command}\n${stripAnsi(e.stdout ?? '')}${stripAnsi(e.stderr ?? '')}${e.message ?? ''}\n`
          }
        }
      })
    )
    let stageFailed = false
    for (const outcome of outcomes) {
      output += outcome.segment
      commandTimings.push({ command: outcome.command, elapsedMs: outcome.elapsedMs })
      if (outcome.ok) {
        passed += 1
      } else {
        stageFailed = true
      }
    }
    if (stageFailed) {
      return { ok: false, output: output.slice(-8000), passed }
    }
  }
  const finalResult = { ok: true as const, output: output.slice(-8000), passed }
  if (cacheKey) setCachedCheckResult(cacheKey, finalResult)
  const totalElapsedMs = Date.now() - runStartedAt
  const slowWarning = formatSlowLandingChecksWarning(totalElapsedMs, commandTimings)
  if (slowWarning) {
    log.warn(`${project.name}: ${slowWarning}`)
    return { ...finalResult, slowWarning }
  }
  return finalResult
}

function committedStateLabel(branch: string, checksPassed: number): string {
  return checksPassed > 0
    ? `committed and verified on \`${branch}\``
    : `committed on \`${branch}\` (nothing verified)`
}

/**
 * Run the project's post-landing commands in its trunk checkout, once per merged landing.
 *
 * ⛔ **The same runner shape as the checks, deliberately.** Operator-declared shell commands run
 * with `spawnEnv()` plus the project's own `env`, `shell: true`, thirty minutes per command, in
 * order, stopping at the first failure. The one difference that matters is *when*: checks gate
 * the merge, these run after it — so a red step here is reported, never un-landed. See the hook
 * in `landTask`.
 *
 * ⚠️ The caller names the checkout: this is the trunk the merge just moved, not the task's
 * workspace. A deploy script must see the landed trunk, and the pooled worktree may already be
 * released or reclaimed by the time this runs.
 */
export async function runPostLanding(
  project: Project,
  cwd: string,
  task?: Pick<Task, 'id' | 'seq'>
): Promise<{ ok: boolean; output: string; passed: number; failedCommand?: string }> {
  const policy = policyFor(project)
  const commands = policy.postLanding
  const env: Record<string, string> = { ...spawnEnv(), NO_COLOR: '1', FORCE_COLOR: '0' }
  for (const [k, v] of Object.entries(policy.env)) {
    env[k] = String(v)
  }
  let output = ''
  let passed = 0
  for (let i = 0; i < commands.length; i += 1) {
    const command = commands[i]
    if (!command) continue
    setLandingProgress(task?.id, {
      phase: 'post_landing',
      startedAt: Date.now(),
      command,
      step: i + 1,
      totalSteps: commands.length
    })
    try {
      const result = await spawn.runShellCommand(command, {
        cwd,
        env,
        maxBuffer: 8 * 1024 * 1024,
        timeout: checkTimeoutMs
      })
      output += `$ ${command}\n${stripAnsi(result.stdout)}${stripAnsi(result.stderr)}\n`
      passed += 1
    } catch (err) {
      const e = err as { stdout?: string; stderr?: string; message?: string }
      output += `$ ${command}\n${stripAnsi(e.stdout ?? '')}${stripAnsi(e.stderr ?? '')}${e.message ?? ''}\n`
      return { ok: false, output: output.slice(-8000), passed, failedCommand: command }
    }
  }
  return { ok: true, output: output.slice(-8000), passed }
}

/**
 * Run the project's checks against the branch as the agent committed it, and report. Moves nothing.
 *
 * ⛔ The commit is not conditional on the result — the daemon never authors or unwinds one. What the
 * check decides is the **verdict**: a red one rests the task carrying the output, and the commit
 * stays exactly where the agent put it.
 *
 * ⚠️ A project that declares no checks gets `ok: true` with a reason that says so. An empty list must
 * never read as a clean verification; that is the first day of every project.
 */
export const verifyOnly: LandingStrategy = {
  id: 'verify-only',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    const conflicted = await storedConflictRefusal(ctx)
    if (conflicted) return conflicted
    if (await treeBlocksLanding(ctx)) {
      return { ok: false, reason: UNCOMMITTED_REASON }
    }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    if (policyFor(ctx.project).checkStages.length === 0) {
      return {
        strategy: 'verify-only',
        ok: true,
        branch: ctx.branch,
        checksPassed: 0,
        reason:
          `committed on \`${ctx.branch}\` — **nothing was verified**: this project declares no ` +
          'check commands. Add them in Project settings.'
      }
    }
    const checks = await runChecks(ctx.project, ctx.workspacePath, ctx.task)
    return checks.ok
      ? {
          strategy: 'verify-only',
          ok: true,
          branch: ctx.branch,
          checksPassed: checks.passed,
          ...(checks.slowWarning ? { slowCheckWarning: checks.slowWarning } : {}),
          reason: `committed on \`${ctx.branch}\` and the project checks passed`
        }
      : {
          strategy: 'verify-only',
          ok: false,
          branch: ctx.branch,
          reason: 'the project checks failed',
          checkOutput: checks.output
        }
  }
}

/**
 * Rebase, check, fast-forward the **local** trunk, retire the branch. Never touches a remote.
 *
 * ⛔ **Only into a clean trunk, and this is the constraint the whole policy is shaped around.** Git
 * refuses outright to update a branch a worktree holds — measured 2026-08-30: *"fatal: refusing to
 * fetch into branch 'refs/heads/main' checked out at ..."* — and the operator's own checkout is
 * normally that worktree. So the merge is a `merge --ff-only` **inside the trunk**, attempted only
 * when the trunk has nothing uncommitted in it.
 *
 * ⛔ And when it does not, the branch is kept and the task says so. The tool never stashes, resets,
 * or otherwise reaches into a checkout somebody is typing in — the operator's uncommitted work is
 * not the tool's to move.
 */
export const mergeLocal: LandingStrategy = {
  id: 'merge-local',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    if (!mandateAllows(ctx.task, 'land')) {
      return { ok: false, reason: 'the task has no authority to land' }
    }
    if (ctx.task.verification === 'required') {
      return { ok: false, reason: 'task requires human verification before landing' }
    }
    const conflicted = await storedConflictRefusal(ctx)
    if (conflicted) return conflicted
    if (await treeBlocksLanding(ctx)) {
      return { ok: false, reason: UNCOMMITTED_REASON }
    }
    if (await tipIsRescue(ctx.workspacePath, ctx.project)) return { ok: false, reason: RESCUE_TIP_REASON }
    // ⛔ Preflight: refuse before the rebase and the project checks run when the trunk cannot
    // take the merge. t259 failed here: a dirty trunk was discovered only after both had run,
    // so the wait was spent and the reason named a count instead of the files.
    // ⚠️ Only when this task lands onto the project's own trunk — a planner-branch landing
    // never touches the trunk checkout, so its state is irrelevant.
    if (landingTargetFor(ctx.task, ctx.project) === policyFor(ctx.project).landingTarget) {
      const blocked =
        trunkOccupiedBy(ctx.project, ctx.task.id) ??
        (await trunkNotReady(ctx.project.root, landingTargetFor(ctx.task, ctx.project), ctx.project))
      if (blocked) {
        const isError = blocked.startsWith('the trunk could not be read:')
        return {
          ok: false,
          trunkBusy: !isError,
          reason: isError
            ? blocked
            : `the trunk is not ready to receive this: ${blocked}. ` +
              'The branch is intact — it will land by itself once the trunk is free.'
        }
      }
    }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    const target = landingTargetFor(ctx.task, ctx.project)
    const driver = requireDriver(ctx.project)

    upsertResource({
      id: landResourceId(ctx.project.id),
      projectId: ctx.project.id,
      kind: 'exclusive',
      label: `${ctx.project.name} landing`,
      capacity: 1
    })
    const turn = await awaitLandTurn(ctx)
    if (!turn.lock) {
      const waited = Math.round(landQueue.waitMs / 1000)
      return {
        strategy: 'merge-local',
        ok: false,
        branch: ctx.branch,
        reason:
          turn.gaveUp === 'cancelled'
            ? 'this task was cancelled while it was queued to land'
            : `another task is still landing after ${waited}s of waiting for a turn`,
        ...(turn.queuedBehind ? { contendedWith: turn.queuedBehind } : {})
      }
    }

    try {
      // ⛔ Re-check the trunk before the rebase and the checks: it may have become dirty since
      // `canLand` ran, and running a rebase plus the project's checks first only to fail on a
      // dirty trunk wastes both and buries the reason. The post-checks gate below stays — the
      // trunk can equally become dirty while the checks run.
      if (target === policyFor(ctx.project).landingTarget) {
        const blockedEarly =
          trunkOccupiedBy(ctx.project, ctx.task.id) ??
          (await trunkNotReady(ctx.project.root, target, ctx.project))
        if (blockedEarly) {
          const isError = blockedEarly.startsWith('the trunk could not be read:')
          return {
            strategy: 'merge-local',
            ok: false,
            trunkBusy: !isError,
            branch: ctx.branch,
            reason: isError
              ? blockedEarly
              : `not merged: ${blockedEarly}. ` +
                'The branch is intact — merge it when the trunk is free.'
          }
        }
      }
      // ⚠️ The local target, never `origin/<target>`. Rebasing onto the remote would quietly make
      // this policy depend on a fetch, which is the thing it exists to avoid.
      //
      // ⛔ Through the same helper `readMergeability` asks, and that is the whole point: the two had
      // separate copies of this rule, disagreed on the default policy, and t59 was told its branch
      // was clean against `origin/main` and then failed rebasing onto `main`.
      const base = landingBaseFor(ctx.project, ctx.policy, false, ctx.task)
      setLandingProgress(ctx.task.id, { phase: 'rebasing', startedAt: Date.now() })
      const rebased = await driver.rebaseBranch(ctx.workspacePath, ctx.branch, base)
      if (!rebased.ok) {
        return {
          strategy: 'merge-local',
          ok: false,
          branch: ctx.branch,
          reason: rebased.reason
        }
      }

      const checks = await runChecks(ctx.project, ctx.workspacePath, ctx.task)
      if (!checks.ok) {
        return {
          strategy: 'merge-local',
          ok: false,
          branch: ctx.branch,
          reason: 'the project checks failed after rebase',
          checkOutput: checks.output
        }
      }

      const commit = await resolveBranchTip(ctx.workspacePath, ctx.branch)
      // ⛔ Resolved *after* the rebase, which is the only moment it is the parent of what lands.
      // `runs.trunk_sha_before` is the same idea read at dispatch and is a different commit; the
      // whole point of recording this pair is that `retireBranch` below makes the branch unavailable
      // and nothing else identifies the task's commits afterwards. See `Task.landedBaseSha`.
      const baseSha = await revParse(ctx.workspacePath, base)

      if (target === policyFor(ctx.project).landingTarget) {
        // ⛔ The trunk has to be clean and on the target. Anything else and the work stays on its
        // branch with a sentence naming what is in the way, because the alternative is editing a
        // working tree somebody is using.
        const blocked =
          trunkOccupiedBy(ctx.project, ctx.task.id) ??
          (await trunkNotReady(ctx.project.root, target, ctx.project))
        if (blocked) {
          const isError = blocked.startsWith('the trunk could not be read:')
          return {
            strategy: 'merge-local',
            ok: false,
            trunkBusy: !isError,
            branch: ctx.branch,
            commit,
            reason: isError
              ? blocked
              : `${committedStateLabel(ctx.branch, checks.passed)}, but not merged: ${blocked}. ` +
                'The branch is intact — merge it when the trunk is free.'
          }
        }

        setLandingProgress(ctx.task.id, { phase: 'merging', startedAt: Date.now() })
        try {
          await driver.fastForwardTrunk(ctx.project, target, ctx.branch, commit)
        } catch (err) {
          return {
            strategy: 'merge-local',
            ok: false,
            branch: ctx.branch,
            commit,
            reason:
              `${committedStateLabel(ctx.branch, checks.passed)}, but the trunk would not fast-forward: ` +
              (errorMessage(err))
          }
        }
      } else {
        // Landing into a non-trunk branch (such as the planner's branch)
        setLandingProgress(ctx.task.id, { phase: 'merging', startedAt: Date.now() })
        try {
          await parkOtherHolders(ctx.project, target, ctx.workspacePath)
          await driver.fastForwardBranch(ctx.project, ctx.workspacePath, target, commit, null)
        } catch (err) {
          return {
            strategy: 'merge-local',
            ok: false,
            branch: ctx.branch,
            commit,
            reason:
              `${committedStateLabel(ctx.branch, checks.passed)}, but could not update \`${target}\`: ` +
              (errorMessage(err))
          }
        }
      }

      // The fast-forward above is the proof `retireBranch` requires: every commit on the branch is
      // now on the target.
      // ⚠️ The answer is kept rather than discarded: a branch another worktree still holds is left
      // alone, and *"the branch was deleted"* is a claim the landing message makes out loud.
      const branchDeleted = await retireBranch(ctx.workspacePath, ctx.branch, ctx.project)
      log.info(`merged t${ctx.task.seq} (${commit.slice(0, 8)}) into ${target}, not pushed`)
      return {
        strategy: 'merge-local',
        ok: true,
        commit,
        ...(baseSha ? { base: baseSha } : {}),
        branch: ctx.branch,
        branchDeleted,
        checksPassed: checks.passed,
        ...(checks.slowWarning ? { slowCheckWarning: checks.slowWarning } : {}),
        pushed: false,
        reason:
          target === policyFor(ctx.project).landingTarget
            ? `merged into local \`${target}\` as ${commit.slice(0, 8)}. Not pushed.`
            : `merged into planner branch \`${target}\` as ${commit.slice(0, 8)}.`
      }
    } finally {
      release(turn.lock.id)
    }
  }
}

/**
 * Rebase, check, and fast-forward a target **ref** that is checked out nowhere.
 *
 * ⛔ **This exists because `merge-local` structurally cannot do it.** `merge-local` runs
 * `git merge --ff-only` *inside the operator's own trunk checkout* and is gated on that checkout
 * having the target branch checked out and clean — which is correct, because git refuses to update a
 * branch a worktree holds. Under Plan & Split a child lands onto its **planner's** branch, so under
 * `merge-local` every child would need the operator's own checkout parked on the plan branch. That
 * is never acceptable: the trunk is the operator's, and agents work in a pooled worktree.
 *
 * So the fast-forward is done with `update-ref`, from inside the child's own worktree, against a
 * branch nothing has checked out. ⛔ **The precondition is verified, not assumed.** It happens to be
 * true while children run — the planner is `blocked` and its workspace was parked on a detached HEAD
 * when phase 1 ended — but "true today" and "checked" are different things, and this is the one
 * place in the feature where being wrong corrupts a branch rather than failing a task.
 *
 * ⛔ **`update-ref` is given the old value.** The three-argument form fails if the ref has moved
 * since it was read, which makes the whole thing a compare-and-swap rather than a blind write: a
 * sibling that lands in the window between the ancestry proof and the write loses the race and
 * retries, instead of having its commits silently discarded.
 */
export const mergeBranch: LandingStrategy = {
  id: 'merge-branch',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    if (!mandateAllows(ctx.task, 'land')) {
      return { ok: false, reason: 'the task has no authority to land' }
    }
    if (ctx.task.verification === 'required') {
      return { ok: false, reason: 'task requires human verification before landing' }
    }
    const conflicted = await storedConflictRefusal(ctx)
    if (conflicted) return conflicted
    if (await treeBlocksLanding(ctx)) {
      return { ok: false, reason: UNCOMMITTED_REASON }
    }
    if (await tipIsRescue(ctx.workspacePath, ctx.project)) return { ok: false, reason: RESCUE_TIP_REASON }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    const target = landingTargetFor(ctx.task, ctx.project)
    const driver = requireDriver(ctx.project)

    // ⛔ Keyed on the **branch**, not the project. Two siblings finishing together contend for the
    // plan branch, and nothing else in the fleet does — while an ordinary task landing onto `main`
    // in the same project must not be made to wait behind them. Same queue mechanism, different key.
    const resourceId = `land-branch:${ctx.project.id}:${target}`
    upsertResource({
      id: resourceId,
      projectId: ctx.project.id,
      kind: 'exclusive',
      label: `${ctx.project.name} ${target}`,
      capacity: 1
    })
    const turn = await awaitLandTurn(ctx, resourceId)
    if (!turn.lock) {
      const waited = Math.round(landQueue.waitMs / 1000)
      return {
        strategy: 'merge-branch',
        ok: false,
        branch: ctx.branch,
        reason:
          turn.gaveUp === 'cancelled'
            ? 'this task was cancelled while it was queued to land'
            : `another task is still landing onto \`${target}\` after ${waited}s of waiting`,
        ...(turn.queuedBehind ? { contendedWith: turn.queuedBehind } : {})
      }
    }

    try {
      // ⛔ **Park a pooled slot still sitting on the target — first, before the rebase.**
      //    This is the deadlock t197 hit, and it is structural rather than unlucky: the planner's own
      //    workspace holds the plan branch, and if parking it at the end of phase 1 did not take —
      //    a slot busy, a switch refused, a daemon restart — then every child of that plan is refused
      //    its landing for ever. The children rest at `awaiting_human`, which is not a settled status,
      //    so the planner stays `blocked` on them and nothing in the fleet can move any of it again.
      //    ⚠️ Only this tool's own pool members are freed. The operator's trunk, and any worktree
      //    they made themselves, are left where they are — so the refusal below still stands for the
      //    one kind of holder that actually means somebody is working.
      //    ⛔ **Before the rebase, not before the write.** Freeing a slot commits whatever an
      //    interrupted run left in it *onto the target*, so a park done later would move the target
      //    after this branch had already been rebased onto it — and the ancestry proof below would
      //    then refuse the landing it had just made possible.
      await parkPooledHolders(ctx.project, target, ctx.workspacePath)

      // ⚠️ The local ref always. A plan branch is never pushed — see `docs/landing.md` — so there is
      // no `origin/<target>` to prefer and asking for one would resolve to nothing.
      setLandingProgress(ctx.task.id, { phase: 'rebasing', startedAt: Date.now() })
      const rebased = await driver.rebaseBranch(ctx.workspacePath, ctx.branch, target)
      if (!rebased.ok) {
        return {
          strategy: 'merge-branch',
          ok: false,
          branch: ctx.branch,
          reason: rebased.reason
        }
      }

      const checks = await runChecks(ctx.project, ctx.workspacePath, ctx.task)
      if (!checks.ok) {
        return {
          strategy: 'merge-branch',
          ok: false,
          branch: ctx.branch,
          reason: 'the project checks failed after rebase',
          checkOutput: checks.output
        }
      }

      const commit = await resolveBranchTip(ctx.workspacePath, ctx.branch)
      const baseSha = await revParse(ctx.workspacePath, target)

      // ⛔ The precondition, checked rather than trusted. A branch checked out in *any* worktree of
      // this repository — the operator's trunk or another pooled slot — must not be moved under it.
      const heldBy = await branchCheckedOutIn(ctx.project, target)
      if (heldBy) {
        return {
          strategy: 'merge-branch',
          ok: false,
          branch: ctx.branch,
          commit,
          reason:
            `${committedStateLabel(ctx.branch, checks.passed)}, but not merged: \`${target}\` is ` +
            `checked out at ${heldBy}, and moving a branch a worktree holds is what git refuses ` +
            'outright. The branch is intact.'
        }
      }

      // ⛔ The ancestry proof. `update-ref` will happily move a branch backwards or sideways; only a
      // fast-forward is a merge. The rebase above should guarantee it, and this asks anyway, because
      // a merge strategy that silently does the wrong thing looks exactly like one that worked.
      if (baseSha && !(await isAncestorOf(ctx.workspacePath, baseSha, commit))) {
        return {
          strategy: 'merge-branch',
          ok: false,
          branch: ctx.branch,
          commit,
          reason:
            `${committedStateLabel(ctx.branch, checks.passed)}, but \`${target}\` moved to a commit ` +
            'this branch does not contain, so the merge would not be a fast-forward. The branch is intact.'
        }
      }

      setLandingProgress(ctx.task.id, { phase: 'merging', startedAt: Date.now() })
      try {
        // ⛔ Compare-and-swap: the third argument is the value read above, so a sibling that landed
        // in between makes this fail rather than lose its commits.
        await driver.fastForwardBranch(ctx.project, ctx.workspacePath, target, commit, baseSha)
      } catch (err) {
        return {
          strategy: 'merge-branch',
          ok: false,
          branch: ctx.branch,
          commit,
          reason:
            `${committedStateLabel(ctx.branch, checks.passed)}, but \`${target}\` would not ` +
            `fast-forward: ${errorMessage(err)}`
        }
      }

      const branchDeleted = await retireBranch(ctx.workspacePath, ctx.branch, ctx.project)
      log.info(`merged t${ctx.task.seq} (${commit.slice(0, 8)}) into ${target} by ref, not pushed`)
      return {
        strategy: 'merge-branch',
        ok: true,
        commit,
        ...(baseSha ? { base: baseSha } : {}),
        branch: ctx.branch,
        branchDeleted,
        checksPassed: checks.passed,
        ...(checks.slowWarning ? { slowCheckWarning: checks.slowWarning } : {}),
        pushed: false,
        reason: `merged into \`${target}\` as ${commit.slice(0, 8)}. Not pushed.`
      }
    } finally {
      release(turn.lock.id)
    }
  }
}

/**
 * Which worktree has this branch checked out, or null if none does.
 *
 * ⚠️ Reads the VCS driver's workspace list, which enumerates the trunk *and* every pooled slot from
 * any one of them — so asking from inside a child's workspace still sees the operator's checkout.
 * ⛔ A failure to answer reads as *held*, not as free: this gate exists to protect a branch, and the
 * safe direction when the VCS cannot be asked is to decline the merge.
 */
async function branchCheckedOutIn(project: Project, branch: string): Promise<string | null> {
  try {
    const workspaces = await requireDriver(project).listWorkspaces(project)
    const holder = workspaces.find((entry) => entry.branch === branch)
    return holder ? holder.path : null
  } catch {
    return 'an unreadable worktree list'
  }
}

async function isAncestorOf(cwd: string, ancestor: string, descendant: string): Promise<boolean> {
  try {
    await git(cwd, ['merge-base', '--is-ancestor', ancestor, descendant])
    return true
  } catch {
    return false
  }
}

/**
 * Where **this task's** work starts, which is not always where the landing's range starts.
 *
 * ⛔ **Landing is measured against `origin/<target>` and attribution must not be** (t369, reported
 * 2026-09-11). The measurement is right: `landedRef` asks what the *remote* has, because a landing
 * that only moved a local branch has not landed. But the range `origin/main..HEAD` is *everything
 * the push put on the remote*, and on a machine whose local trunk is ahead of origin that includes
 * every earlier task's commits the branch is sitting on top of. Measured that day: one landing
 * recorded **23** commits for a task that wrote **1**, and twenty-two of them were other tasks'.
 * They are all real commits and the push really did put them there — they are simply not this
 * task's work, and `task_commits` is read as *"where did this task's work go"* and fed to the
 * quality reviewer as the diff to grade.
 *
 * ⛔ So attribution starts from the **local** target as it stood before the rebase, when that commit
 * is both downstream of the pushed base and an ancestor of what landed — the two conditions that
 * make it a tighter honest floor rather than a guess. Fail either and the answer is the base the
 * landing already had, because a narrower range nobody can prove is worse than a wide one that is
 * merely generous.
 *
 * ⚠️ `mergeLocal` needs none of this: its base *is* the local target, so the two agree and this
 * returns it unchanged.
 */
async function attributionBase(
  cwd: string,
  base: string | null,
  localTargetBefore: string | null,
  head: string
): Promise<string | null> {
  if (!base || !localTargetBefore || base === localTargetBefore) return base
  if (!(await isAncestorOf(cwd, base, localTargetBefore))) return base
  if (!(await isAncestorOf(cwd, localTargetBefore, head))) return base
  return localTargetBefore
}

/**
 * Why the trunk cannot take a fast-forward right now, or null.
 *
 * ⚠️ Read-only. Three questions, and each one is a state the operator created deliberately: a dirty
 * tree, a detached HEAD, or a different branch checked out. None of them is an error, and none of
 * them is the tool's to fix.
 */

/**
 * Who, other than `self`, has the trunk leased — as the sentence a hold reason carries — or null.
 *
 * ⛔ **Asked before the checkout is.** A trunk task between edits can leave the tree clean for a
 * moment, and a fast-forward in that moment would move `HEAD` under a live agent. The lease is the
 * scheduler's own record that somebody is working there, so it outranks what `git status` says.
 */
export function trunkOccupiedBy(project: Project, self: string): string | null {
  const holder = trunkHolder(project)
  if (!holder) return null
  const id = holder.holder.startsWith('reland:') ? holder.holder.slice('reland:'.length) : holder.holder
  if (id === self) return null
  const task = getTask(id) ?? taskOfSession(id)
  if (task && task.id === self) return null

  // If the holder has settled or ended, the lease is stale and can be released.
  const session = task ? null : getSession(id)
  const dead = (task && TERMINAL_STATUSES.has(task.status)) || (session && sessionEnded(session.state))
  if (dead) {
    release(holder.id)
    return null
  }

  return task ? `t${task.seq} is working in the trunk` : 'a trunk task is working in the trunk'
}

export async function trunkNotReady(
  root: string,
  target: string,
  project?: Project
): Promise<string | null> {
  return ((project ? driverFor(project) : null) ?? gitDriver).trunkNotReady(root, target)
}

export const leaveBranch: LandingStrategy = {
  id: 'leave-branch',
  async canLand() {
    return { ok: true }
  },
  async land(ctx) {
    return { strategy: 'leave-branch', ok: true, branch: ctx.branch }
  }
}

/**
 * How long a task waits its turn to land, and how often it asks.
 *
 * ⚠️ **Mutable so the tests can shorten it, and written by nothing else.** Fifteen minutes is sized
 * against the thing actually being waited for: one landing is a fetch, a rebase, the project's own
 * checks — which `runChecks` allows thirty minutes *per command* — and a push. A wait shorter than a
 * plausible check run would turn every slow landing into the hand-off this exists to remove.
 */
export const landQueue = { waitMs: 15 * 60 * 1000, pollMs: 500 }

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

/** Whoever is holding this project's landing lock, if it is not us. */
function landingHolder(resourceId: string, self: string): string | null {
  return openClaims(resourceId).find((c) => c.holder !== self)?.holder ?? null
}

/**
 * Record that this task landed after that one.
 *
 * ⚠️ Returns false rather than throwing on every refusal, because each one is a reason the *edge*
 * cannot exist and none of them is a reason not to land: the holder may be a task this fleet no
 * longer has, and the edge may already run the other way — t26 waiting on t27 while t27 already
 * declares it waits on t26 is a cycle `addDependency` is right to reject and wrong to fail a landing
 * over. The wait below is what serialises the two; the edge only records that it happened.
 */
function noteLandingOrder(taskId: string, holderId: string): boolean {
  if (holderId === taskId || !getTask(holderId)) return false
  try {
    addDependency(taskId, holderId)
    return true
  } catch (err) {
    log.debug(`no landing-order edge from ${taskId.slice(0, 8)} to ${holderId.slice(0, 8)}:`, err)
    return false
  }
}

/**
 * Queue behind whoever is landing, rather than losing to them.
 *
 * ⛔ **Measured 2026-08-29.** t26 and t27 finished within the same second; one landed and the other
 * was told *"Landing failed: another task is landing right now"* and handed to a person, with a real
 * commit sitting on an intact branch. Nothing was wrong with that branch — it had simply arrived
 * second at a door that admits one at a time. The lock was doing its job; the *caller* was treating a
 * queue as a failure.
 *
 * ⭐ **The wait happens inside the run that is already waiting.** The losing task holds its workspace
 * and its session for the duration either way, so polling costs nothing it was not already spending,
 * and — unlike releasing and re-dispatching — it cannot start a second agent over work that is
 * already finished.
 *
 * ⛔ **Which is also why the task is not moved to `blocked`.** The dependency edge is recorded so the
 * ordering is visible and durable, but `blocked` is the status of work waiting to be *dispatched*,
 * and `admitDependents` would walk this task to `ready` the moment the holder completed. A finished
 * task made ready is a task the scheduler will hand to an agent again. The edge is a fact; the status
 * would be an instruction, and the wrong one.
 *
 * ⚠️ Bounded, and it gives up on a cancel. An unbounded wait inside a completion is a deadlock with a
 * patient face, and a task the operator has cancelled must not go on holding a workspace to land work
 * they just said they did not want.
 */
async function awaitLandTurn(
  ctx: LandingContext,
  resourceId: string = landResourceId(ctx.project.id)
): Promise<{
  lock: ResourceClaim | null
  queuedBehind: string | null
  gaveUp?: 'timeout' | 'cancelled'
}> {
  const first = claim(resourceId, ctx.task.id)
  // ⭐ The overwhelmingly common path: nobody else is landing, and this costs one synchronous query.
  if (first) return { lock: first, queuedBehind: null }

  const holder = landingHolder(resourceId, ctx.task.id)
  const linked = holder ? noteLandingOrder(ctx.task.id, holder) : false
  const other = holder ? getTask(holder) : null
  addMessage(
    ctx.task.id,
    'system',
    `Waiting to land behind ${other ? `t${other.seq}` : 'another task'}`,
    null,
    [],
    { detail: `${other ? `t${other.seq} (${other.title})` : 'Another task'} is landing now; landing is serialised per project so rebases cannot race for the trunk. This task is queued behind it${linked ? ' and now depends on it' : ''}, and will land by itself.` }
  )
  log.info(`t${ctx.task.seq} is queued behind ${other ? `t${other.seq}` : 'another task'} to land`)

  const deadline = Date.now() + landQueue.waitMs
  while (Date.now() < deadline) {
    await sleep(landQueue.pollMs)
    const status = getTask(ctx.task.id)?.status
    if (status === 'cancelling' || status === 'cancelled') {
      return { lock: null, queuedBehind: holder, gaveUp: 'cancelled' }
    }
    const got = claim(resourceId, ctx.task.id)
    if (got) return { lock: got, queuedBehind: holder }
  }
  return { lock: null, queuedBehind: holder, gaveUp: 'timeout' }
}

/**
 * Why the tool may not reach `origin`'s repository on its own, or null when it may (t903).
 *
 * ⛔ **A person's explicit yes before anything is opened on a repository they do not maintain.**
 * t902's project was a clone of `Optiscaler-Client/Optiscaler-Client` with a fork beside it; its
 * finish policy was `pull-request`, and the landing opened PR #116 on the upstream with nobody
 * asked. The pull request is refused unless `origin` reads `own` — `unknown` included, because a
 * pull request is the one landing whose whole purpose is to reach other people.
 *
 * ⚠️ A push is gated only where GitHub *says* the repository is somebody else's. Pushing the trunk
 * of a repository this machine cannot read the permission of (not on github.com, no `gh`) is what
 * `commit-and-push` has always done, and git refuses a push the account may not make by itself.
 */
async function originRefusal(ctx: LandingContext, action: 'push' | 'pull-request'): Promise<string | null> {
  if ((await tryGit(ctx.workspacePath, ['remote', 'get-url', 'origin'])) === null) return null
  const reading = await repotrust.remoteTrust(ctx.workspacePath, 'origin')
  if (reading.trust === 'own') return null
  if (action === 'push' && reading.trust === 'unknown') return null
  return (
    `${repotrust.describeTrust(reading)}. Warmstart never ` +
    (action === 'push' ? 'pushes to' : 'opens a pull request on') +
    ' a repository you do not maintain on its own. The branch is kept. To contribute it, make your ' +
    'fork home (Project settings) and use Propose upstream… on the task: it shows exactly what ' +
    'would be sent, and sends nothing until you click'
  )
}

export const autoLand: LandingStrategy = {
  id: 'auto-land',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    if (!mandateAllows(ctx.task, 'land')) {
      return { ok: false, reason: 'the task has no authority to land' }
    }
    if (ctx.task.verification === 'required') {
      return { ok: false, reason: 'task requires human verification before landing' }
    }
    const conflicted = await storedConflictRefusal(ctx)
    if (conflicted) return conflicted
    if (await treeBlocksLanding(ctx)) {
      return { ok: false, reason: UNCOMMITTED_REASON }
    }
    if (await tipIsRescue(ctx.workspacePath, ctx.project)) return { ok: false, reason: RESCUE_TIP_REASON }
    const refused = await originRefusal(ctx, 'push')
    if (refused) return { ok: false, reason: refused }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    const target = landingTargetFor(ctx.task, ctx.project)
    const driver = requireDriver(ctx.project)

    // ⛔ Exclusive for the whole of rebase-check-push. Released in `finally` without exception.
    upsertResource({
      id: landResourceId(ctx.project.id),
      projectId: ctx.project.id,
      kind: 'exclusive',
      label: `${ctx.project.name} landing`,
      capacity: 1
    })
    // ⭐ Waits its turn rather than losing the race. See `awaitLandTurn`.
    const turn = await awaitLandTurn(ctx)
    if (!turn.lock) {
      const waited = Math.round(landQueue.waitMs / 1000)
      return {
        strategy: 'auto-land',
        ok: false,
        branch: ctx.branch,
        reason:
          turn.gaveUp === 'cancelled'
            ? 'this task was cancelled while it was queued to land'
            : `another task is still landing after ${waited}s of waiting for a turn`,
        ...(turn.queuedBehind ? { contendedWith: turn.queuedBehind } : {})
      }
    }
    const lock = turn.lock

    try {
      const remote = await hasRemote(ctx.workspacePath)
      if (remote) await driver.fetch(ctx.workspacePath, 'origin', undefined, { prune: true })
      // ⛔ The same helper `readMergeability` asks, so the check and the act cannot disagree.
      // ⚠️ With the task, so a branch whose target is not the project's trunk is rebased onto the
      // target it will actually be merged into.
      const base = landingBaseFor(ctx.project, ctx.policy, remote, ctx.task)
      // ⚠️ Read **before** the rebase, because the rebase is what makes it unrecoverable: after it,
      // `refs/heads/<target>` and `origin/<target>` have the same relationship to HEAD and nothing
      // remembers which commits the branch was already carrying. See `attributionBase`.
      const localTargetBefore = await revParse(ctx.workspacePath, `refs/heads/${target}`)

      setLandingProgress(ctx.task.id, { phase: 'rebasing', startedAt: Date.now() })
      const rebased = await driver.rebaseBranch(ctx.workspacePath, ctx.branch, base)
      if (!rebased.ok) {
        return {
          strategy: 'auto-land',
          ok: false,
          branch: ctx.branch,
          reason: rebased.reason
        }
      }

      const checks = await runChecks(ctx.project, ctx.workspacePath, ctx.task)
      if (!checks.ok) {
        return {
          strategy: 'auto-land',
          ok: false,
          branch: ctx.branch,
          reason: 'the project checks failed after rebase',
          checkOutput: checks.output
        }
      }

      const commit = await resolveBranchTip(ctx.workspacePath, ctx.branch)
      // ⛔ After the rebase, for the reason `mergeLocal` states: `retireBranch` below is about to
      // make this range unrecoverable any other way.
      const baseSha = await attributionBase(
        ctx.workspacePath,
        await revParse(ctx.workspacePath, base),
        localTargetBefore,
        commit
      )

      if (remote) {
        setLandingProgress(ctx.task.id, { phase: 'pushing', startedAt: Date.now() })
        await driver.pushToTarget(ctx.workspacePath, 'origin', ctx.branch, target)
      } else if (driver.capabilities.storedConflicts) {
        setLandingProgress(ctx.task.id, { phase: 'merging', startedAt: Date.now() })
        await driver.fastForwardTrunk(ctx.project, target, ctx.branch, commit)
      } else {
        setLandingProgress(ctx.task.id, { phase: 'merging', startedAt: Date.now() })
        // No remote: fast-forward the local target in the trunk instead. Same outcome, no invention.
        await git(ctx.project.root, ['fetch', ctx.workspacePath, `${ctx.branch}:${target}`])
      }

      // The push above is the proof `retireBranch` requires: every commit on the branch is now on
      // the target. ⚠️ HEAD is the landed commit here, so this detaches exactly where the two
      // hand-written lines it replaced did.
      const branchDeleted = await retireBranch(ctx.workspacePath, ctx.branch, ctx.project)

      log.info(`landed t${ctx.task.seq} (${commit.slice(0, 8)}) onto ${target}`)
      return {
        strategy: 'auto-land',
        ok: true,
        commit,
        ...(baseSha ? { base: baseSha } : {}),
        branch: ctx.branch,
        branchDeleted,
        checksPassed: checks.passed,
        ...(checks.slowWarning ? { slowCheckWarning: checks.slowWarning } : {}),
        pushed: !!remote,
        checkOutput: checks.output,
        // ⚠️ Carried on the *success* too, because "it landed, after waiting for t26" is the sentence
        // the operator who started both tasks needs, and it is the only evidence that the queue ran.
        ...(turn.queuedBehind ? { contendedWith: turn.queuedBehind } : {})
      }
    } catch (err) {
      return {
        strategy: 'auto-land',
        ok: false,
        branch: ctx.branch,
        reason: errorMessage(err)
      }
    } finally {
      release(lock.id)
    }
  }
}

/**
 * Open a pull request instead of landing.
 *
 * ⛔ **`gh` is wrapped, never vendored** (D7). GitHub's API is a moving target with auth agentyard
 * has no business holding; `gh` already solves both and the operator already has it configured. If it
 * is absent, this refuses *before* doing anything rather than pushing a branch and then discovering
 * it cannot open the PR.
 *
 * ⚠️ The important difference from `auto-land`: this **does not rebase and does not run the project
 * checks**. A pull request exists so that CI and a person do that. Rebasing here would rewrite a
 * branch somebody is about to review, and running checks locally would duplicate what the PR is for.
 */
/**
 * Resolve public-safe pull request title and body.
 *
 * ⛔ **Never leaks raw task prompts or personal information.**
 * In t846, `ctx.task.title` contained the raw first task message (which often includes
 * user instructions, personal account names, login details, etc.), exposing private data
 * to external Git hosts.
 *
 * Resolution precedence:
 * 1. Explicit PR message from the agent/tool (`ctx.prTitle`, `ctx.prBody`).
 * 2. LLM controller summary generated from the branch commits and diff stat.
 * 3. Deterministic safe fallback: `ctx.task.titleSummary` or commit subject from `HEAD`,
 *    with a bulleted commit log. Raw `ctx.task.title` is NEVER used.
 */
export async function resolvePullRequestDetails(
  ctx: LandingContext,
  baseSha: string | null
): Promise<{ title: string; body: string }> {
  const policy = policyFor(ctx.project)
  const formatTitle = (raw: string) => {
    const clean = raw.trim().replace(/^t\d+:\s*/i, '').trim()
    return `t${ctx.task.seq}: ${clean}`.slice(0, 120)
  }

  const formatBody = (description: string) => {
    return [
      description.trim(),
      '',
      '---',
      `Opened by Warmstart for task t${ctx.task.seq}.`,
      '',
      `- branch: \`${ctx.branch}\``,
      `- base: \`${policy.landingTarget}\``,
      '',
      '⚠️ Written by an agent. The project checks were **not** run locally — that is what this pull request is for.'
    ].join('\n')
  }

  // 1. Explicit PR title provided by caller/tool (e.g. land_work, task_complete)
  if (ctx.prTitle?.trim()) {
    const bodyDesc = ctx.prBody?.trim() ?? ''
    return {
      title: formatTitle(ctx.prTitle),
      body: bodyDesc ? formatBody(bodyDesc) : [
        `Opened by Warmstart for task t${ctx.task.seq}.`,
        '',
        `- branch: \`${ctx.branch}\``,
        `- base: \`${policy.landingTarget}\``,
        '',
        '⚠️ Written by an agent. The project checks were **not** run locally — that is what this pull request is for.'
      ].join('\n')
    }
  }

  // 2. Ask controller to summarize PR from commits and diff stat
  const revisionRange = baseSha ? `${baseSha}..${ctx.branch}` : ctx.branch
  const commits = await git(ctx.workspacePath, ['log', '--format=%h %s', revisionRange]).catch(() => '')
  const diffStat = await git(ctx.workspacePath, ['diff', '--stat', revisionRange]).catch(() => '')

  if (commits.trim() || diffStat.trim()) {
    try {
      const summary = await requestPullRequestSummary({
        commits: commits.trim(),
        diffStat: diffStat.trim(),
        ...(ctx.task.titleSummary ? { taskHint: ctx.task.titleSummary } : {})
      })
      if (summary?.title) {
        return {
          title: formatTitle(summary.title),
          body: formatBody(summary.body)
        }
      }
    } catch (err) {
      log.warn(`t${ctx.task.seq}: controller PR summarization failed, using fallback:`, err)
    }
  }

  // 3. Fallback: safe technical summary (titleSummary or commit subject) — NEVER raw task.title
  let fallbackTitle: string
  if (ctx.task.titleSummary?.trim()) {
    fallbackTitle = ctx.task.titleSummary.trim()
  } else {
    const headSubject = await git(ctx.workspacePath, ['log', '-1', '--format=%s', ctx.branch]).catch(() => '')
    fallbackTitle = headSubject.trim() || `Pull request for ${ctx.branch}`
  }

  const commitsList = await git(ctx.workspacePath, ['log', '--format=- %s', revisionRange]).catch(() => '')
  const fallbackDesc = commitsList.trim() ? `### Changes\n\n${commitsList.trim()}` : ''

  return {
    title: formatTitle(fallbackTitle),
    body: fallbackDesc ? formatBody(fallbackDesc) : [
      `Opened by Warmstart for task t${ctx.task.seq}.`,
      '',
      `- branch: \`${ctx.branch}\``,
      `- base: \`${policy.landingTarget}\``,
      '',
      '⚠️ Written by an agent. The project checks were **not** run locally — that is what this pull request is for.'
    ].join('\n')
  }
}

/**
 * Where a fork-based pull request comes from, or null when the project pushes to `origin`.
 *
 * ⛔ Both slugs are read off the remotes, never typed into config: `gh` needs `owner/repo` for the
 * base and the fork's owner for the head, and a remote URL is the one place both already are. A
 * remote that is not on github.com throws — guessing would open the PR somewhere nobody meant.
 */
async function forkHead(ctx: LandingContext): Promise<{ remote: string; owner: string; base: string } | null> {
  const remote = policyFor(ctx.project).pushRemote
  if (!remote) return null
  const forkUrl = await git(ctx.workspacePath, ['remote', 'get-url', remote])
  const baseUrl = await git(ctx.workspacePath, ['remote', 'get-url', 'origin'])
  const fork = parseGitHubRepo(forkUrl)
  const base = parseGitHubRepo(baseUrl)
  if (!fork || !base) {
    throw new Error(
      `a pull request from \`${remote}\` needs both it and origin on github.com ` +
        `(${remote}: ${forkUrl}; origin: ${baseUrl})`
    )
  }
  return { remote, owner: fork.owner, base: gitHubSlug(base) }
}

export const pullRequest: LandingStrategy = {
  id: 'pull-request',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    if (!mandateAllows(ctx.task, 'push')) {
      // ⛔ `push`, not `land`. Opening a PR does not put anything on the trunk, so it needs the
      // narrower authority - and a task that may only push should be able to use this strategy.
      return { ok: false, reason: 'the task has no authority to push' }
    }
    const conflicted = await storedConflictRefusal(ctx)
    if (conflicted) return conflicted
    if (await treeBlocksLanding(ctx)) {
      return { ok: false, reason: UNCOMMITTED_REASON }
    }
    if (await tipIsRescue(ctx.workspacePath, ctx.project)) return { ok: false, reason: RESCUE_TIP_REASON }
    if (!(await hasRemote(ctx.workspacePath))) {
      return { ok: false, reason: 'no origin remote, so there is nowhere to open a pull request' }
    }
    const pushRemote = policyFor(ctx.project).pushRemote
    if (pushRemote && (await tryGit(ctx.workspacePath, ['remote', 'get-url', pushRemote])) === null) {
      return {
        ok: false,
        reason:
          `this project pushes pull requests to the \`${pushRemote}\` remote, and this repository has ` +
          `no remote by that name. Add it (\`git remote add ${pushRemote} <your fork's URL>\`), or ` +
          'clear Push remote in Project settings to push to origin.'
      }
    }
    if (!which('gh')) {
      return {
        ok: false,
        reason:
          'the GitHub CLI (`gh`) is not on PATH. Warmstart wraps it rather than talking to the ' +
          'GitHub API itself, so that it never holds a token of yours. Install it, or set the ' +
          "project's landing strategy to `leave-branch`."
      }
    }
    const refused = await originRefusal(ctx, 'pull-request')
    if (refused) return { ok: false, reason: refused }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    try {
      const driver = requireDriver(ctx.project)
      // ⛔ Push first and separately. If the PR call fails, the work is already safe on the remote
      // and the operator can open one by hand - which is a much better failure than a branch that
      // exists only on this machine.
      //
      // ⚠️ **Retried with `--force-with-lease` on a rejected non-fast-forward.** The closing
      // contract every run gets only forbids rewriting commits already on the *landing target*
      // (`prompt.ts`) - squashing commits already pushed as this task's own open pull request is
      // explicitly allowed, because that branch is nobody's but this task's. A plain push cannot
      // land history rewritten that way, so the first attempt's rejection is expected, not a
      // failure to report: retrying force is what "update the existing PR" means on a branch this
      // tool owns. `--force-with-lease` (no expected value) still refuses if the remote moved for a
      // reason other than this task's own earlier push - the same compare-and-swap safety a plain
      // force-push does not have.
      //
      // ⛔ **A fork moves the push and the head, never the base** (t897). `origin` is the repository
      // the work is for, so the PR is opened *on it* (`--repo`) from `<fork owner>:<branch>`; the
      // branch itself goes to the fork, which is the only remote a contributor can write to.
      // ⛔ Again here, not only in `canLand`: this is the call that reaches other people, and the
      // authority to make it must not depend on every caller having asked first.
      const refused = await originRefusal(ctx, 'pull-request')
      if (refused) return { strategy: 'pull-request', ok: false, branch: ctx.branch, reason: refused }
      const fork = await forkHead(ctx)
      const remote = fork?.remote ?? 'origin'
      setLandingProgress(ctx.task.id, { phase: 'pushing', startedAt: Date.now() })
      if (!driver.capabilities.autoSnapshot) {
        try {
          await git(ctx.workspacePath, ['push', '--set-upstream', remote, ctx.branch])
        } catch (err) {
          if (!/rejected|non-fast-forward|fetch first/i.test(errorMessage(err))) throw err
          await git(ctx.workspacePath, ['push', '--force-with-lease', '--set-upstream', remote, ctx.branch])
        }
      } else {
        try {
          await driver.push(ctx.workspacePath, remote, ctx.branch, false)
        } catch (err) {
          if (!/rejected|non-fast-forward|fetch first/i.test(errorMessage(err))) throw err
          await driver.push(ctx.workspacePath, remote, ctx.branch, true)
        }
      }
      // ⚠️ How gh names this PR's head: the bare branch on origin, `<owner>:<branch>` from a fork.
      const head = fork ? `${fork.owner}:${ctx.branch}` : ctx.branch
      const repoArgs = fork ? ['--repo', fork.base] : []

      const commit = await resolveBranchTip(ctx.workspacePath, ctx.branch)
      // ⚠️ A merge base rather than the target's tip: this strategy does not rebase, so the target
      // may carry commits this branch does not. The merge base is the commit the branch actually
      // diverged from, which is the range a reviewer wants either way.
      const baseSha = await mergeBase(ctx.workspacePath, landingTargetFor(ctx.task, ctx.project), ctx.branch)
      const { title, body } = await resolvePullRequestDetails(ctx, baseSha)

      const resolved = which('gh')
      if (!resolved) throw new Error('gh vanished between the check and the call')
      const call = launchArgs(resolved, [
        'pr',
        'create',
        ...repoArgs,
        '--base',
        landingTargetFor(ctx.task, ctx.project),
        '--head',
        head,
        '--title',
        title,
        '--body',
        body
      ])
      let prUrl: string | undefined
      try {
        const { stdout } = await spawn.run(call.command, call.args, {
          cwd: ctx.workspacePath,
          env: spawnEnv(),
          maxBuffer: 4 * 1024 * 1024,
          timeout: 120_000
        })

        // `gh pr create` prints the URL and nothing else worth having.
        prUrl = pullRequestUrlIn(stdout)
        log.info(`opened a pull request for t${ctx.task.seq}: ${prUrl ?? 'url not reported'}`)
      } catch (err) {
        const msg = errorMessage(err)
        if (/already exists/i.test(msg)) {
          // ⛔ `pullRequestUrlIn`, not the first URL: this message quotes the `gh pr create` command
          // line, title and body included, ahead of gh's own URL. t389 recorded `…/issues/133` here.
          prUrl = pullRequestUrlIn(msg)
          if (!prUrl) {
            try {
              const viewCall = launchArgs(resolved, [
                'pr',
                'view',
                head,
                ...repoArgs,
                '--json',
                'url',
                '--jq',
                '.url'
              ])
              const { stdout: viewOut } = await spawn.run(viewCall.command, viewCall.args, {
                cwd: ctx.workspacePath,
                env: spawnEnv(),
                maxBuffer: 4 * 1024 * 1024,
                timeout: 15_000
              })
              prUrl = pullRequestUrlIn(viewOut)
            } catch {
              // Ignore failure to query view
            }
          }
          log.info(`pull request already exists for t${ctx.task.seq}: ${prUrl ?? 'url not found'}`)
        } else {
          throw err
        }
      }

      // A PR is not a fire-and-forget URL. Persist its exact identity before this coding run is
      // allowed to finish; the zero-token reconciler owns the days between opening and merge.
      if (!prUrl) {
        const viewCall = launchArgs(resolved, [
          'pr', 'view', head, ...repoArgs, '--json', 'url', '--jq', '.url'
        ])
        const { stdout: viewOut } = await spawn.run(viewCall.command, viewCall.args, {
          cwd: ctx.workspacePath,
          env: spawnEnv(),
          maxBuffer: 4 * 1024 * 1024,
          timeout: 15_000
        })
        prUrl = pullRequestUrlIn(viewOut)
      }
      if (!prUrl) throw new Error('GitHub opened the pull request but did not report its URL')
      recordPullRequestDelivery({
        taskId: ctx.task.id,
        projectId: ctx.project.id,
        url: prUrl,
        target: landingTargetFor(ctx.task, ctx.project),
        branch: ctx.branch,
        headSha: commit
      })

      return {
        strategy: 'pull-request',
        ok: true,
        commit,
        ...(baseSha ? { base: baseSha } : {}),
        branch: ctx.branch,
        pushed: true,
        ...(prUrl ? { prUrl } : {}),
        ...(fork ? { pushRemote: fork.remote } : {})
      }
    } catch (err) {
      // ⚠️ The branch is pushed by now in most failure paths, which is deliberate. Say so, rather
      // than leaving somebody to guess whether their work escaped the machine.
      return {
        strategy: 'pull-request',
        ok: false,
        branch: ctx.branch,
        reason:
          `${errorMessage(err)} ` +
          `(the branch \`${ctx.branch}\` may already be pushed - check the remote before redoing work)`
      }
    }
  }
}

/**
 * A trunk task's landing: verify what it committed on the target, in the trunk, and push if asked.
 *
 * ⛔ **Nothing to rebase and nothing to merge**, because the commits are on the local target already
 * — that is what working in the trunk means, and the operator chose it knowing so. What is left of
 * the ladder is the verdict and the push. ⚠️ A red check does not undo anything: the commits stay on
 * `main`, the task says so, and the retry that follows is sent to an agent to fix forward.
 *
 * ⚠️ Under the same per-project landing lease as every other landing, because the checks read the
 * trunk's tree and a `merge-local` fast-forward mid-check would change what they were reading.
 */
export const trunkLanding: LandingStrategy = {
  id: 'trunk',

  async canLand(ctx) {
    if (!projectUsesGitBranches(ctx.project)) return { ok: false, reason: 'project is not a git repository' }
    if (ctx.policy === 'commit-and-push' && !mandateAllows(ctx.task, 'land')) {
      return { ok: false, reason: 'the task has no authority to push' }
    }
    const target = landingTargetFor(ctx.task, ctx.project)
    const driver = requireDriver(ctx.project)
    const head = (await driver.trunkBranch(ctx.project.root, target).catch(() => null)) ?? 'HEAD'
    if (head !== target) {
      const switchHint = driver.capabilities.autoSnapshot ? `jj new ${target}` : `git switch ${target}`
      return {
        ok: false,
        reason:
          `the trunk has ${head === 'HEAD' ? 'a detached HEAD' : `\`${head}\``} checked out rather than ` +
          `\`${target}\` — switch it back with \`${switchHint}\` and land again`
      }
    }
    if (
      driver.capabilities.storedConflicts &&
      ((await driver.hasConflicts(ctx.project.root, target)) || (await driver.hasConflicts(ctx.project.root, '@')))
    ) {
      return {
        ok: false,
        reason:
          'the trunk has unresolved VCS conflicts — resolve the conflicts before landing'
      }
    }
    return { ok: true }
  },

  async land(ctx): Promise<LandingResult> {
    const target = landingTargetFor(ctx.task, ctx.project)
    const pushes = ctx.policy === 'commit-and-push'
    const driver = requireDriver(ctx.project)
    upsertResource({
      id: landResourceId(ctx.project.id),
      projectId: ctx.project.id,
      kind: 'exclusive',
      label: `${ctx.project.name} landing`,
      capacity: 1
    })
    const turn = await awaitLandTurn(ctx)
    if (!turn.lock) {
      return {
        strategy: 'trunk',
        ok: false,
        branch: target,
        reason:
          turn.gaveUp === 'cancelled'
            ? 'this task was cancelled while it was queued to land'
            : `another task is still landing after ${Math.round(landQueue.waitMs / 1000)}s of waiting for a turn`,
        ...(turn.queuedBehind ? { contendedWith: turn.queuedBehind } : {})
      }
    }
    try {
      const commit = await resolveBranchTip(ctx.project.root, target)
      const checks =
        policyFor(ctx.project).checkStages.length > 0
          ? await runChecks(ctx.project, ctx.project.root, ctx.task)
          : { ok: true, output: '', passed: 0 }
      if (!checks.ok) {
        return {
          strategy: 'trunk',
          ok: false,
          branch: target,
          commit,
          reason: `the project checks failed in the trunk — the commits are on \`${target}\` already and nothing was undone`,
          checkOutput: checks.output
        }
      }
      if (pushes) {
        setLandingProgress(ctx.task.id, { phase: 'pushing', startedAt: Date.now() })
        try {
          if (driver.capabilities.autoSnapshot) {
            await driver.pushToTarget(ctx.project.root, 'origin', target, target)
          } else {
            await git(ctx.project.root, ['push', 'origin', `${target}:${target}`])
          }
        } catch (err) {
          const trunkState = checks.passed > 0 ? 'verified in the trunk' : 'committed in the trunk (nothing verified)'
          return {
            strategy: 'trunk',
            ok: false,
            branch: target,
            commit,
            reason:
              `${trunkState}, but \`git push origin ${target}\` was refused: ${errorMessage(err)}. ` +
              `If \`origin/${target}\` moved, pull it into the trunk and push again`
          }
        }
      }
      log.info(`trunk landing of t${ctx.task.seq} (${commit.slice(0, 8)}) on ${target}${pushes ? ', pushed' : ''}`)
      return {
        strategy: 'trunk',
        ok: true,
        commit,
        ...(ctx.trunkBase ? { base: ctx.trunkBase } : {}),
        checksPassed: checks.passed,
        ...(checks.slowWarning ? { slowCheckWarning: checks.slowWarning } : {}),
        pushed: pushes
      }
    } finally {
      release(turn.lock.id)
    }
  }
}

const STRATEGIES: Record<LandingStrategyId, LandingStrategy> = {
  'auto-land': autoLand,
  'leave-branch': leaveBranch,
  'pull-request': pullRequest,
  'verify-only': verifyOnly,
  'merge-local': mergeLocal,
  'merge-branch': mergeBranch,
  trunk: trunkLanding
}

/**
 * ⛔ Through `landingStrategyIdFor`, which `worktrees.ts` reads too. The mapping used to live here,
 * where the file that cuts the branches could not see it — see `landingbase.ts` for what that cost.
 */
export function strategyFor(
  project: Project,
  policy?: FinishPolicy,
  task?: Pick<Task, 'landingTarget'> | null
): LandingStrategy {
  return STRATEGIES[landingStrategyIdFor(project, policy, task)] ?? leaveBranch
}

export { isTaskLanding }

/**
 * Run the project's post-landing commands after a merge moved its trunk, and say what happened.
 *
 * ⛔ **Only when the trunk actually moved.** `verify-only` and `leave-branch` succeed without
 * merging anything, `pull-request` lands elsewhere, and `merge-branch` moves a planner branch —
 * none of those is a new trunk state to act on. `merge-local` can also land into a planner
 * branch, so the target has to be the project's own trunk as well as the strategy being one
 * that merges into it. Returns null when there is nothing to run, so the common case posts no
 * extra line at all.
 *
 * ⛔ **A red step is a message, never an un-landing.** The merge already happened and the branch
 * is retired; failing the task now would claim the work did not land when it did. The task's
 * status is left exactly as the landing left it.
 */
async function runPostLandingIfMerged(
  ctx: LandingContext,
  result: LandingResult
): Promise<{ headline: string; detail: string } | null> {
  if (!result.ok || result.nothingToLand) return null
  if (result.strategy !== 'merge-local' && result.strategy !== 'trunk' && result.strategy !== 'auto-land') {
    return null
  }
  if (landingTargetFor(ctx.task, ctx.project) !== policyFor(ctx.project).landingTarget) return null
  const commands = policyFor(ctx.project).postLanding
  if (commands.length === 0) return null
  const run = await runPostLanding(ctx.project, ctx.project.root, ctx.task)
  if (run.ok) {
    log.info(`${ctx.project.name}: ${run.passed} post-landing command(s) passed`)
    return {
      headline: `Post-landing: ${run.passed} command(s) passed`,
      detail: commands.map((c) => `$ ${c}`).join('\n')
    }
  }
  log.warn(`${ctx.project.name}: post-landing step failed: ${run.failedCommand}`)
  return {
    headline: `Post-landing step failed: ${run.failedCommand ?? 'a command'}`,
    detail:
      `${run.output}\n\nThe landing itself stands — the work is on ` +
      `\`${policyFor(ctx.project).landingTarget}\` and the branch is retired. Re-run the command ` +
      `by hand in ${ctx.project.root}.`
  }
}

/**
 * Land, or fall back honestly.
 *
 * ⛔ Nothing is ever forced. A task that cannot land keeps its branch, gets an `awaiting_human` entry
 * that says exactly why, and leaves the repository in a state a person can act on.
 */
export async function landTask(ctx: LandingContext): Promise<LandingResult> {
  const initialStatus = getTask(ctx.task.id)?.status ?? ctx.task.status
  beginLanding(ctx.task.id)
  // Announced, because nothing else changes on the row when a landing starts: without this the
  // Tasks table would go on saying `running` until the landing's own first status write.
  emit({ type: 'task.changed', task: getTask(ctx.task.id) ?? ctx.task })
  try {
    const strategy = strategyFor(ctx.project, ctx.policy, ctx.task)

  // ⛔ Every report this function makes goes through these two, so `quiet` is one decision rather
  // than six. See `LandingContext.quiet`: a conversation landing owns its own thread line and must
  // not have its task rested, because the conversation has not finished.
  const say = (text: string, detail?: string, event?: MessageEvent): void => {
    if (!ctx.quiet) addMessage(ctx.task.id, 'system', text, null, [], { ...(event ? { event } : {}), ...(detail ? { detail } : {}) })
  }
  const continuedMidFlight = (status: Task['status'] | undefined): boolean =>
    initialStatus !== 'ready' && status === 'ready'
  const restForHuman = (holdReason: string): void => {
    if (ctx.quiet) return
    // ⛔ A human reply during a background retry landing already requeued this task (`ready`).
    // Leaving it in `ready` ensures the reply dispatches instead of being stranded at `awaiting_human`.
    if (continuedMidFlight(getTask(ctx.task.id)?.status)) return
    setStatus(ctx.task.id, 'awaiting_human', { assignee: 'human', holdReason })
  }
  // ⭐ A trunk that is merely occupied is a hold, and the tick ends it (`retryQueuedLandings`). Said
  // once, on the way in: the tick re-attempts every ten seconds and a line per attempt is a wall.
  const queueForTrunk = (reason: string): void => {
    if (ctx.quiet) return
    const current = getTask(ctx.task.id)
    if (continuedMidFlight(current?.status)) return
    if (current?.status !== 'landing_queued') {
      say(`Queued to land: ${oneLine(reason)}`, `${reason} Nothing needs doing — it lands by itself.`, 'finish.held')
    }
    setStatus(ctx.task.id, 'landing_queued', { assignee: null, holdReason: reason })
  }
  // ⭐ The empty commit guard's one outcome, reached from before the strategy and — as a backstop —
  // from after it. Same words as `decideFinish`'s (`noCommitsReason`).
  const heldEmpty = (ref: string, tail = ' ⛔ The branch has been kept until you press Complete.'): LandingResult => {
    const reason = noCommitsReason(ctx.branch, ref)
    say('Not landed: the agent made no commits', `${reason.charAt(0).toUpperCase()}${reason.slice(1)}${tail}`, 'landing.failed')
    restForHuman(NO_COMMITS_HOLD)
    return { strategy: strategy.id, ok: false, branch: ctx.branch, reason, noCommits: true }
  }

  // ⛔ Before the strategy, and only when the workspace is clean. A task that produced **no commits**
  // has nothing to land, and saying "landed as <the commit that was already there>" is not a
  // harmless overstatement - it tells somebody their change reached the trunk. Uncommitted work is a
  // different case entirely and is left to `canLand`, which refuses it and says where the work is.
  // ⚠️ Not for a task that asked to be checked. "Nothing landed" is still an outcome its author
  // wanted to see before it was called done, and skipping the review because the diff turned out
  // empty decides that for them.
  // ⚠️ Not for the trunk strategy: it has no branch to be empty, and `decideTrunkFinish` has already
  // established that the run committed something before a landing was chosen.
  if (
    projectUsesGitBranches(ctx.project) &&
    strategy.id !== 'trunk' &&
    ctx.task.verification !== 'required' &&
    !(await treeBlocksLanding(ctx))
  ) {
    const target = landingTargetFor(ctx.task, ctx.project)
    const base = await landedRef(ctx.workspacePath, target, ctx.project)
    // ⛔ **What only this branch holds**, not `base..branch` (t731 ← t734). The branch is cut from the
    // local target, so on a trunk ahead of its remote `base..branch` is the trunk's unpushed backlog:
    // t731 committed nothing, read as 5 commits here, and was reported as landing t729's `ab96d6f5`.
    // ⚠️ A branch git cannot measure keeps the old count, which errs toward attempting the landing.
    const own = await commitsOnlyOn(ctx.workspacePath, ctx.branch, target, [], undefined, ctx.project).catch(
      () => commitsAhead(ctx.workspacePath, ctx.branch, base)
    )
    if (own === 0) {
      // ⛔ **Asked before the verdict, because the verdict is otherwise unfalsifiable.** Everything
      // this branch reads — a clean tree, a branch level with the trunk — is equally true of a task
      // that answered a question and of a task whose entire output was stashed out from under it.
      // The stash list is the one place those two differ, and nothing used to look at it.
      const stashed = await stashesFrom(ctx.workspacePath, ctx.branch)
      if (stashed > 0) {
        const reason =
          `\`${ctx.branch}\` has no commits and the workspace is clean, but this repository is ` +
          `holding ${stashed} stash(es) taken off that branch — the work an interrupted run left ` +
          'behind. That is not nothing to land.'
        say(
          'Not landed: the work is in a stash',
          `${reason} ⚠️ Recover it with \`git stash list\` and \`git stash apply\` in ` +
            `${ctx.workspacePath}. ⛔ The branch has been kept.`,
          'landing.failed'
        )
        restForHuman(`the work is in a stash, not on \`${ctx.branch}\``)
        return { strategy: strategy.id, ok: false, branch: ctx.branch, reason }
      }
      // ⛔ **Names the ref it compared.** This said `main` while comparing `origin/main`, which is
      // not a wording quibble: on 2026-08-29 t22's agent pushed its own commit to `origin/main`, and
      // the operator was told the branch carried nothing `main` did not have while their `main` was
      // two commits short of it. A message that names the wrong ref is worse than no message,
      // because it is checkable and it checks out false.
      const behind = (await commitsAhead(ctx.workspacePath, base, target)) ?? 0
      if (behind > 0) {
        const retired = await finishWithoutLanding(ctx.workspacePath, ctx.branch, base, ctx.project)
        say(
          `Nothing to land: \`${base}\` already has it`,
          `\`${ctx.branch}\` carries no commits that \`${base}\` does not already have, and the ` +
            'workspace is clean.' +
            ` The work reached \`${base}\` without passing through here — your \`${target}\` is ` +
            `${behind} commit(s) behind it, so run \`git pull\` in the trunk to see it.` +
            retired.note
        )
        return {
          strategy: strategy.id,
          ok: true,
          branch: ctx.branch,
          nothingToLand: true,
          branchDeleted: retired.deleted
        }
      }
      // ⭐ Empty commit guard: if no commits were produced and no work landed, ask a person.
      return heldEmpty(base)
    }
  }

  const allowed = await strategy.canLand(ctx)

  if (!allowed.ok && allowed.trunkBusy) {
    queueForTrunk(allowed.reason ?? 'the trunk is busy')
    return { strategy: strategy.id, ok: false, branch: ctx.branch, trunkBusy: true, reason: allowed.reason ?? 'the trunk is busy' }
  }
  if (!allowed.ok) {
    const fallback = await leaveBranch.land(ctx)
    say(
      `Not landed: ${oneLine(allowed.reason ?? 'the landing was refused')}`,
      `${allowed.reason ?? 'the landing was refused'}. ${await whereTheWorkIs(ctx.workspacePath, ctx.branch, landingTargetFor(ctx.task, ctx.project), ctx.project)}`,
      'landing.failed'
    )
    restForHuman(`the work is done but did not land: ${allowed.reason}`)
    return { ...fallback, ok: false, reason: allowed.reason }
  }

  const result = await strategy.land(ctx)
  // ⛔ **A landing whose tip is its own base moved nothing of this task's, whatever the strategy
  // says** (t731 ← t734). `base` is where this task's work starts (`attributionBase`); a tip equal to
  // it means the rebase and the fast-forward carried no commit of the branch's own, and *"Landed as
  // <sha>"* would name somebody else's commit — t731 named t729's `ab96d6f5`, recorded it as its own
  // in `task_commits`, and a quality review would have graded t729's work as t731's. The guard above
  // is what should catch this; this is the backstop that makes the false sentence unreachable.
  if (result.ok && result.commit && result.base && sameCommit(result.commit, result.base)) {
    log.warn(`t${ctx.task.seq} landing moved nothing of its own (${result.commit.slice(0, 8)}); not reported as landed`)
    const target = landingTargetFor(ctx.task, ctx.project)
    return heldEmpty(
      target,
      (result.pushed ? ` ⚠️ The landing still pushed \`${target}\` as it already stood.` : '') +
        (result.branchDeleted ? ' The empty branch was deleted.' : ' ⛔ The branch has been kept until you press Complete.')
    )
  }
  // ⚠️ Named by seq, not by id. `contendedWith` is a task id because that is what the resource broker
  // records; an operator reading a message wants `t26`.
  const behind = result.contendedWith ? getTask(result.contendedWith) : null
  if (!result.ok && result.trunkBusy) {
    queueForTrunk(result.reason ?? 'the trunk is busy')
  } else if (!result.ok) {
    // ⚠️ `result.reason` is kept whole in the detail: a conflict names its paths and a check failure
    // its command, and the line above the expander is only the first clause of that.
    say(
      `Not landed: ${oneLine(result.reason ?? 'the landing did not complete')}`,
      `Landing failed: ${result.reason}. ` +
        (await whereTheWorkIs(ctx.workspacePath, ctx.branch, landingTargetFor(ctx.task, ctx.project))) +
        // ⭐ A task that failed *only* because it was queued has nothing wrong with it, and the action
        // is a retry rather than an investigation. That is the difference between an operator opening
        // a branch to find out what broke and an operator pressing one button.
        (result.contendedWith
          ? ' Nothing is wrong with the branch — it waited its turn behind ' +
            `${behind ? `t${behind.seq}` : 'another task'} and the wait ran out. Landing it again is ` +
            'all this needs.'
          : '') +
        // ⚠️ The tail, because that is where a test runner puts its summary — and this message's detail
        // is also what `resolveChecksOnTask` hands the agent (through `messageBody`), so it has to
        // reach back far enough to name the failing test. 2,000 characters of coloured output did
        // not (t344).
        (result.checkOutput ? `\n\n${result.checkOutput.slice(-4000)}` : ''),
      'landing.failed'
    )
    restForHuman(`landing failed: ${result.reason}`)
  } else {
    // ⛔ **Written here, on the one path every strategy's success goes through.** The branch this
    // range names has usually just been deleted by `retireBranch`, and after that nothing else in
    // the system can say which commits on the trunk were this task's. A task that lands without
    // this recorded is permanently unreviewable — there is no backfill, only a refusal later.
    recordLandedRange(ctx.task.id, result.base ?? null, result.commit ?? null)
    // ⛔ **And the commits themselves, one row each.** The range above is exact for the ordinary
    // task — one landing, one commit — and cannot describe a task that lands twice: the second
    // landing's base is wherever the trunk had got to, so `base..head` across the pair contains
    // every other task that landed in between. `task_commits` names what this task put on the
    // target and nothing else, and `resolveRange` prefers it. See `taskcommits.ts`.
    const landed = await recordLandedCommits(ctx, result)
    const said = landedMessage(
      { ...result, ...(landed === null ? {} : { commitsLanded: landed }) },
      landingTargetFor(ctx.task, ctx.project),
      behind
    )
    // ⛔ Handed back rather than posted under `quiet`, so one landing puts one *"Landed as …"* line
    // on the thread however many callers want to describe it. See `LandingResult.message`.
    const post = await runPostLandingIfMerged(ctx, result)
    if (ctx.quiet) {
      result.message = post
        ? { headline: said.headline, detail: `${said.detail}\n\n${post.headline}\n${post.detail}` }
        : said
    } else {
      say(
        said.headline,
        said.detail,
        result.strategy === 'verify-only' || result.strategy === 'leave-branch' ? 'landing.kept' : 'landing.landed'
      )
      if (post) say(post.headline, post.detail)
    }
  }
    return result
  } finally {
    endLanding(ctx.task.id)
    const task = getTask(ctx.task.id)
    if (task) emit({ type: 'task.changed', task })
  }
}

/**
 * What a successful landing said it did, in the words of somebody who did not watch it happen.
 *
 * ⛔ **The one sentence this used to be was true and told nobody anything.** *"Landed as a166a6a
 * onto main."* is the whole of what an operator saw for a landing that had rebased the branch onto
 * the trunk, run every check the project declares and waited for them, fast-forwarded the trunk, and
 * deleted a branch it had just proved held nothing new. Four facts the daemon knew, discarded at the
 * moment they were worth stating — and the one thing the sentence *did* say, a bare sha, is the
 * thing a person is least able to check. Each clause below is written only when the fact behind it
 * is known, so a strategy that does not verify says nothing about verification rather than implying
 * it happened.
 *
 * ⛔ **The headline keeps its exact shape**, sha then `onto` then target: `taskcommits.ts` reads it
 * back off the thread to salvage the commits of every task that landed before `task_commits`
 * existed, matching on the message's opening words. The backticks are new and that parser was
 * taught both spellings in the same change. ⚠️ A clause may be *appended* to it — `LANDED_AS`
 * matches a prefix and the salvage query is a `like 'Landed as %'` — but nothing may go in front of
 * the sha or between it and the target.
 *
 * ⭐ **And where the work went is part of the headline, not behind the expander** (t369, reported
 * 2026-09-11). *"Landed as `5ebb3b42` onto `main`"* left an operator who had asked for
 * commit·verify·merge·**push** unable to tell whether the push had happened: `main` is both the
 * local branch and the name of the thing on the remote, and the one clause that distinguished them
 * was folded inside a ⓘ nobody opens. A landing that pushed says so on the line; one that only
 * moved the local branch says *that* on the line, because it is the case where the operator's own
 * checkout is now ahead of the remote and nothing else will tell them.
 *
 * ⚠️ Pure and exported for the tests. Composing prose inside `landTask` is what let the old sentence
 * go five months without anybody being able to assert what it says.
 */
export interface LandedMessage {
  /** *Landed as `sha` onto `target`* — the line on the thread, and the shape salvage parses. */
  headline: string
  /** The clauses behind the expander: what was verified, pushed, deleted, and queued behind. */
  detail: string
}

export function landedMessage(
  result: LandingResult,
  target: string,
  behind: { seq: number } | null
): LandedMessage {
  // ⛔ **A strategy that moves nothing never says it landed** (t903). t902 finished under
  // `commit-and-verify` and its thread read *"Landed as `undefined` onto `general`"*: `verify-only`
  // succeeds with no `commit`, and this function had one sentence for every success. ⚠️ Not
  // starting with *Landed as* is also load-bearing — `salvageLandedCommits` parses that prefix.
  if (result.strategy === 'verify-only' || result.strategy === 'leave-branch') {
    const on = result.branch ? ` on \`${result.branch}\`` : ''
    const headline =
      result.strategy === 'leave-branch'
        ? `Kept${on}; nothing landed`
        : result.checksPassed === 0
          ? `Committed${on}; nothing verified and nothing landed`
          : `Verified${on}; nothing landed`
    const parts: string[] = []
    if (result.checksPassed !== undefined) {
      parts.push(
        result.checksPassed === 0
          ? '⚠️ **Nothing was verified** — this project declares no check commands. Add them in ' +
            'Project settings.'
          : `${result.checksPassed} project check${result.checksPassed === 1 ? '' : 's'} passed on the branch as committed.`
      )
    }
    parts.push(`\`${target}\` was not touched; the work stays on the branch, as this finish policy asks.`)
    if (result.slowCheckWarning) parts.push(`⚠️ ${result.slowCheckWarning}`)
    return { headline, detail: parts.join(' ') }
  }
  if (result.strategy === 'pull-request') {
    const prPart = result.prUrl ? `: ${result.prUrl}` : ''
    const headline = `Pull request opened for \`${result.commit?.slice(0, 8)}\` into \`${target}\`${prPart}`
    const parts: string[] = []

    if (result.commitsLanded && result.commitsLanded > 1) {
      parts.push(`${result.commitsLanded} commits, tipped by that one.`)
    }

    if (result.branch) {
      parts.push(`Pushed to \`${result.pushRemote ?? 'origin'}/${result.branch}\`.`)
    }

    if (result.prUrl && !headline.includes(result.prUrl)) {
      parts.push(`Pull request: ${result.prUrl}`)
    }

    if (behind) parts.push(`It queued behind t${behind.seq} and landed once that finished.`)
    return { headline, detail: parts.join(' ') }
  }

  // ⚠️ `undefined` says nothing, and says it on the line as well as in the detail: a strategy that
  // cannot know whether it pushed must not claim either answer. See `LandingResult.pushed`.
  const where =
    result.pushed === true
      ? ` and pushed to \`origin/${target}\``
      : result.pushed === false
        ? ` — local only, **not pushed**`
        : ''
  const headline = `Landed as \`${result.commit?.slice(0, 8)}\` onto \`${target}\`${where}`
  const parts: string[] = []

  if (result.commitsLanded && result.commitsLanded > 1) {
    parts.push(`${result.commitsLanded} commits, tipped by that one.`)
  }

  // ⛔ `undefined` says nothing; `0` says the opposite of verified. See `LandingResult.checksPassed`.
  if (result.checksPassed !== undefined) {
    parts.push(
      result.checksPassed === 0
        ? '⚠️ **Nothing was verified** — this project declares no check commands. Add them in ' +
          'Project settings.'
        : result.strategy === 'trunk'
          ? `Verified: ${result.checksPassed} project check${result.checksPassed === 1 ? '' : 's'} ` +
            'passed in the trunk, on the commits this task made there.'
          : `Verified first: ${result.checksPassed} project check${result.checksPassed === 1 ? '' : 's'} ` +
            `passed on the rebased branch, before anything moved.`
    )
  }

  // ⚠️ Not repeated here: the push is on the headline now, which is where somebody looking for it
  // was looking. What the detail adds is the half the headline cannot say in four words.
  if (result.pushed === false) {
    parts.push(
      result.strategy === 'trunk'
        ? `The agent committed straight onto your local \`${target}\`, which is now ahead of the remote.`
        : `Your local \`${target}\` was fast-forwarded and is now ahead of the remote.`
    )
  }

  if (result.branchDeleted === true && result.branch) {
    parts.push(
      `\`${result.branch}\` held nothing \`${target}\` does not now have, so it was deleted.`
    )
  } else if (result.branchDeleted === false && result.branch) {
    // ⚠️ Untidy, not a failure — `retireBranch` declines a branch another worktree still holds.
    parts.push(`⚠️ \`${result.branch}\` was kept: something still has it checked out.`)
  }

  if (behind) parts.push(`It queued behind t${behind.seq} and landed once that finished.`)
  if (result.slowCheckWarning) parts.push(`⚠️ ${result.slowCheckWarning}`)
  return { headline, detail: parts.join(' ') }
}

/**
 * Enumerate what a successful landing put on the target, and record it.
 *
 * ⚠️ Read from the **project root**, not the workspace: `retireBranch` has already deleted the
 * branch by the time this runs, and the commits are only reachable from the target now. ⚠️ Never
 * throws — a landing that succeeded must not be reported as failed because a `git log` afterwards
 * did not run, and what this cannot enumerate `salvageLandedCommits` recovers later from the
 * *"Landed as …"* message written immediately after it.
 *
 * ⚠️ Returns how many commits it recorded, or `null` when it could not count — which the message
 * treats as *say nothing* rather than as *one*.
 */
async function recordLandedCommits(
  ctx: LandingContext,
  result: LandingResult
): Promise<number | null> {
  if (!result.commit) return null
  const target = landingTargetFor(ctx.task, ctx.project)
  try {
    const enumerated = await landedCommits(ctx.project.root, result.base ?? null, result.commit)
    // ⛔ **The backstop under `attributionBase`.** That narrows the range where it can prove a
    // narrower one; this drops what is left over that another task has already been recorded as
    // landing. Both are needed: the first cannot help a landing with no local trunk ahead of the
    // remote, and the second cannot help commits no task ever recorded. ⚠️ The *tip* is never
    // dropped — a landing that reports a commit must record the commit it reports, and a tip some
    // other task also claims is a genuine double-landing worth seeing in both threads.
    const claimed = claimedByAnotherTask(ctx.task.id, enumerated.map((c) => c.sha))
    const commits = enumerated.filter(
      (c) => !claimed.has(c.sha.toLowerCase()) || c.sha.toLowerCase() === result.commit?.toLowerCase()
    )
    if (commits.length < enumerated.length) {
      log.info(
        `t${ctx.task.seq} landed ${enumerated.length} commit(s), ${enumerated.length - commits.length} ` +
          'of which another task had already recorded as its own; those are not attributed here'
      )
    }
    // ⚠️ The tip alone when the enumeration came back empty. A landing whose recorded base is not
    // an ancestor of its head produces no log output, and one commit recorded beats none.
    recordTaskCommits(ctx.task.id, commits.length > 0 ? commits : [{ sha: result.commit }], target)
    return commits.length > 0 ? commits.length : null
  } catch (err) {
    log.warn(`could not record t${ctx.task.seq}'s landed commits: ${String(err)}`)
    return null
  }
}
