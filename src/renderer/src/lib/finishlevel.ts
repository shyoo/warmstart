import {
  DEFAULT_FLEET_FINISH,
  FINISH_ORDER,
  policyLands,
  policyOfferedInTrunk,
  TERMINAL_STATUSES,
  type FinishPolicy,
  type FinishPolicyChoice,
  type Task,
  type WorkspaceMode,
  type WorkspaceModeChoice
} from '@shared/tasks'

/**
 * The levels the Commit button offers, and the two it does not.
 *
 * ⛔ **Derived from `FINISH_ORDER`, never hand-written**, for the reason the composer's own list
 * carries: three dropdowns each kept their own copy of these and all three still offered
 * `agent-lands` a week after the rename. ⚠️ `await-human` is dropped because it is what the
 * conversation is already doing — offering it under a button called Commit would be a button that
 * does nothing — and `custom` because it is an instruction the project wrote for its *own* finish,
 * which is a different question from what this one commit should do.
 *
 * ⛔ `report-only` for the first reason again, and more strongly: it is the level that says *nothing
 * was ever going to be committed*, so under a button called Commit it is the one option guaranteed
 * to do nothing at all. Excluding it here is why it is safe for it to sit in `FINISH_ORDER`.
 */
export const COMMIT_LEVELS: FinishPolicy[] = FINISH_ORDER.filter(
  (policy) => policy !== 'await-human' && policy !== 'custom' && policy !== 'report-only'
)

/**
 * The levels the Land button offers: the ones the **tool** acts on.
 *
 * ⛔ Derived from `policyLands`, for the reason above and one more of its own. Landing a branch under
 * `commit-only` or `commit-and-verify` is a button that does nothing — those levels leave the branch
 * exactly where the agent put it — and the whole point of this control is that the tool does the last
 * part. ⚠️ `commit·verify·merge` is the one an operator means by "merge it into main".
 */
export const LAND_LEVELS: FinishPolicy[] = FINISH_ORDER.filter(policyLands)

/**
 * The levels a settle-it menu offers when the task holds the trunk lease.
 *
 * ⛔ The work is already on the landing target, so `commit-and-merge` would promise a merge that
 * cannot happen (t583) and `pull-request` needs a branch the task does not have — the daemon
 * refuses that combination outright (`trunkPolicyConflict`). Everything else is honest in both
 * modes, so worktree menus are the full lists unchanged.
 */
export function commitLevelsForMode(mode: WorkspaceMode): FinishPolicy[] {
  return mode === 'trunk' ? COMMIT_LEVELS.filter(policyOfferedInTrunk) : COMMIT_LEVELS
}

export function landLevelsForMode(mode: WorkspaceMode): FinishPolicy[] {
  return mode === 'trunk' ? LAND_LEVELS.filter(policyOfferedInTrunk) : LAND_LEVELS
}

/**
 * ⚠️ The fleet default merges, which a trunk menu cannot offer. A Land button whose fallback is
 * not on its own menu is a button whose ✓ is nowhere, so the trunk fallback is the one landing
 * level left: pushing the target is still landing.
 */
export const TRUNK_LAND_FALLBACK: FinishPolicy = 'commit-and-push'

/**
 * Which workspace mode a task's menus answer to: the task's own pin, else the project's answer
 * the detail carries, else the default pool. Unknown reads as worktree, the mode every menu was
 * written for — hiding levels on a guess would be worse than showing them.
 */
export function effectiveWorkspaceMode(
  taskMode: WorkspaceModeChoice | undefined,
  inherited: WorkspaceMode | undefined
): WorkspaceMode {
  if (taskMode && taskMode !== 'inherit') return taskMode
  return inherited ?? 'worktree'
}

/**
 * ⛔ **`commit-only`, and not the fleet default.** Where a project's own answer is one the Commit
 * menu cannot offer — `await-human`, or a `custom` instruction written for the agent — the honest
 * substitute is the level that does the least: commit, and leave the branch where it is. Falling back
 * to `commit-and-merge` would take a project that deliberately asked for a person to decide and
 * merge its trunk on one press.
 */
export const COMMIT_FALLBACK: FinishPolicy = 'commit-only'

/**
 * ⚠️ The fleet default, which lands by construction. A Land button whose level does not land is a
 * button that does nothing, so the fallback here has to be a landing level rather than the quietest
 * one.
 */
export const LAND_FALLBACK: FinishPolicy = DEFAULT_FLEET_FINISH

/**
 * Which level a settle-it button starts on: the task's own, else the project's, else the fleet's.
 *
 * ⭐ **The bug this closes (t283).** The Commit control was a picker with no value, so its menu
 * opened on the first level in the ladder — `commit-only` — and an operator on a project configured
 * for `commit·verify·merge` was offered the one level that leaves the work sitting on the branch,
 * every time, with nothing on screen saying that was not their project's answer.
 *
 * ⛔ **Not `resolveFinishPolicy`, and this is the whole subtlety.** That function answers
 * `await-human` for an open conversation *above* the project and the fleet — which is correct for
 * "what happens when this task finishes on its own" and useless here, because pressing Commit is
 * precisely the operator overriding that. So the conversation-kind override is stepped around and
 * the remaining tiers are read in their usual order: a level the task already carries wins, because
 * the last press of this button wrote it and a control that forgot its own last answer is worse than
 * one that never had a default.
 *
 * ⚠️ `offered` is the list the menu actually shows, so the answer is always a level that can be
 * picked. A default the menu does not contain is a button whose ✓ is nowhere.
 */
export function defaultLevel(
  taskPolicy: FinishPolicyChoice,
  inherited: FinishPolicy | null | undefined,
  offered: FinishPolicy[],
  fallback: FinishPolicy
): FinishPolicy {
  const wanted = taskPolicy !== 'inherit' ? taskPolicy : inherited
  return wanted && offered.includes(wanted) ? wanted : fallback
}

/**
 * Where the level on a settle-it button came from, as the half-sentence the card prints after it.
 *
 * ⛔ **A default whose origin is invisible is one nobody trusts and everybody overrides** — the
 * same rule the pills follow with `muted`. "Commit·Verify·Merge" on the card answers *what will
 * happen*; this answers *why that one*, which is the question an operator asks the first time the
 * button does something they did not expect.
 *
 * ⚠️ `source` is the tier the daemon resolved the inherited answer from, so a project that says
 * nothing correctly reads as the fleet's rather than as its own.
 */
export function levelOrigin(
  taskPolicy: FinishPolicyChoice,
  inherited: { policy: FinishPolicy; source: string } | null | undefined,
  chosen: FinishPolicy
): string {
  if (taskPolicy !== 'inherit' && taskPolicy === chosen) return 'the level this task already carries'
  if (inherited && inherited.policy === chosen) {
    return inherited.source === 'project' ? 'this project’s default' : 'the fleet default'
  }
  // ⚠️ The fallback, said as one: the tier below asked for something this button cannot do, so
  // silence here would present the substitute as though it were the project's own answer.
  return 'the safe default here, because this project’s own answer is not one this button can do'
}

/**
 * Which settle-it controls the *your call* card draws, from what the workspace actually holds.
 *
 * ⛔ **Three answers to three different questions, and the bug was treating two of them as one**
 * (t581, from t578 on 2026-09-20). *Something to commit* and *something to land* are independent
 * facts about a workspace, and the card used to draw Land only when there was nothing to commit —
 * `!hasDiff && unlandedCommits > 0`. t578's operator had asked their agent to keep backups of the
 * renders it was replacing; the agent made two directories of binaries and rightly left them out of
 * its commit. From that moment `hasDiff` was true for ever, so **Land was never drawn over the
 * squashed commit sitting on the branch** — and Commit, the only control left on the card, re-sent
 * the same instruction into the same session on every press.
 *
 * ⛔ `commit` is a conversation's control only: an ordinary task's uncommitted work is handled by
 * the finish path, which asks its own agent. `land` is not, because committed work with nowhere to
 * go is the same state on either kind.
 *
 * ⚠️ `pending === null` is *not yet read*, and draws nothing. Every control here is an assertion
 * about a tree, and asserting one before the answer arrives is how a card tells somebody there is
 * nothing to lose a moment before there is.
 */
export interface SettleControls {
  /** Draw **Commit**: there are uncommitted files, or the tree could not be read at all. */
  commit: boolean
  /** Draw **Land**: commits are sitting on the branch, whatever else is in the tree. */
  land: boolean
  /** Say so: the read failed, which is not the same as finding nothing. */
  cannotLook: boolean
  /** Warn before Finish: these files go back to the pool with the workspace. */
  uncommitted: boolean
}

/**
 * True when a task is actively orchestrating child subtasks — either it has a non-deleted child
 * that has not settled or is still landing, or its subtask brief alarm is currently armed (t1767).
 *
 * ⛔ Never gate on `spawn_tasks` (the Delegate toggle): it defaults to on for new conversations
 * and stays on after all waves finish, which would hide **Land** when work is ready to merge.
 */
export function isTaskOrchestrating(
  children: ReadonlyArray<Pick<Task, 'status' | 'deletedAt' | 'landing'>> | undefined,
  subtaskBriefAlarm?: { enabled: boolean } | null
): boolean {
  if (subtaskBriefAlarm?.enabled) return true
  if (!children || children.length === 0) return false
  return children.some(
    (child) =>
      child.deletedAt == null &&
      (!TERMINAL_STATUSES.has(child.status) || Boolean(child.landing))
  )
}

export function settleControls(
  conversation: boolean,
  pending: {
    supported: boolean
    hasDiff: boolean
    unlandedCommits: number
  } | null,
  options?: { orchestrating?: boolean }
): SettleControls {
  if (pending === null) return { commit: false, land: false, cannotLook: false, uncommitted: false }
  const orchestrating = Boolean(options?.orchestrating)
  const cannotLook = conversation && !pending.supported
  const uncommitted = conversation && pending.supported && pending.hasDiff
  return {
    commit: uncommitted || cannotLook,
    // ⛔ No `!hasDiff`. See above: a tree holding something the agent is not going to commit must
    // not hide the commits it already made.
    land: !orchestrating && pending.supported && pending.unlandedCommits > 0,
    cannotLook,
    uncommitted
  }
}

/**
 * What the card says when `cannotLook` is set: the line under the buttons, and the Commit tooltip's
 * last sentence.
 *
 * ⛔ **A trunk checkout on another branch was read, not missed** (t788 ← t786). Both used to say
 * *"Could not read this task's workspace … Commit checks the branch out again"*, which is a pooled
 * worktree's remedy: nothing checks a branch out for a trunk task. The agent is authorised to switch
 * the trunk back to its target, so that is what Commit asks for, and what the card says.
 */
export function unreadWorkspaceNotes(pending: {
  reason: string
  trunkOffTarget?: { branch: string | null; target: string }
}): { line: string; tooltip: string } {
  const off = pending.trunkOffTarget
  if (off) {
    const where = off.branch ?? 'a detached HEAD'
    return {
      line: `The trunk checkout is on ${where}, not ${off.target} — Commit asks the agent to switch it back first`,
      tooltip:
        `The trunk checkout is on ${where}, not ${off.target}: the agent switches it back to ${off.target} ` +
        `(never forced) before it commits. Nothing on ${off.branch ?? 'that HEAD'} is moved or lost.`
    }
  }
  return {
    line: `Could not read this task’s workspace (${pending.reason}) — Commit checks the branch out again`,
    tooltip:
      `Could not read this task’s workspace (${pending.reason}), so there is no telling what is ` +
      'uncommitted; the run checks the branch out again.'
  }
}
