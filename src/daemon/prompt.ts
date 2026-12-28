import type { Attachment, DebateVerdict, MessageEvent, Project, Task, TaskMessage } from '@shared/tasks.js'
import type { ThreadCommandId } from '@shared/commands.js'
import { isOpenConversation, policyVerifies, resolveWorkspaceMode } from '@shared/tasks.js'
import { resolveCompletionMode } from '@shared/policy.js'
import { describeAttachment, grantedDirsFor } from './attachments.js'
import { adapter } from './adapters/index.js'
import { checkCommandsFor, getProject, landingTargetFor, policyFor } from './projects.js'
import { coldStartBlock } from './orientation.js'
import { isIntegrationParent, markDelivered, messagesFor, projectUsesGitBranches, runsFor } from './tasks.js'
import { delegateCommandPrompt, delegationClause, delegationRefusal } from './delegation.js'
import { childrenOf as splitChildrenOf } from './split.js'
import {
  agentPositionsFor,
  citationLine,
  citationReport,
  debatePhaseOf,
  flipLine,
  flipReport,
  lastPositionOf,
  seatsOf,
  statedConfidence
} from './debate.js'
import { resolveFinishPolicy } from './finish.js'
import { settings } from './settings.js'
import { lastCompactionLandedAt } from './compaction.js'
import { AGENT_CLI_COMMAND } from './agentcli.js'
import { driverFor } from './vcs/index.js'

/**
 * A prompt and the images that go with it.
 *
 * ⚠️ The paths of these attachments are already written into `text`; the list is here because
 * the *bytes* travel by a route the sentence cannot express, and each adapter takes a different
 * one. See `AdapterCapabilities.imageInput`.
 */
export const PAUSED_FOR_REPLY_NOTE = 'Stopped to deliver a new reply'

export interface BuiltPrompt {
  text: string
  attachments: Attachment[]
}

/**
 * ⚠️ A named constant rather than a literal, because these prompts are assembled through a shell
 * heredoc as often as through an editor and a Windows path through one silently loses a backslash
 * (`AGENTS.md`, *Things that will bite*). One `'\n'` written once is one place for that to go wrong.
 */
const NL = '\n'

/**
 * What the agent is actually told, and what it is being handed along with it.
 *
 * The handoff from a previous run is prepended, because a successor that has to rediscover the state
 * of the branch pays for it twice - once in tokens and once in the mistakes it makes meanwhile.
 *
 * ⛔ Returns the attachments as well as the text, rather than only the text with the paths written
 * into it. The caller needs the list itself: a `spawn-flag` adapter puts the files in its argv, an
 * `inline` one puts the bytes in the envelope, and neither can be recovered from a sentence.
 */
/**
 * Which turn of a plan task this is.
 *
 * ⛔ Derived from whether the plan has pieces yet, not from a stored phase. A phase column would be a
 * second copy of a fact the edges already carry, and the two would disagree the first time a split
 * half-failed. ⚠️ `planning` is also the answer for a planner whose split was refused, which is
 * correct: it is being asked to plan again.
 */
export function planPhaseOf(task: Task): 'planning' | 'resolving' {
  return splitChildrenOf(task.id).length > 0 ? 'resolving' : 'planning'
}

/**
 * What a Plan & Split planner is told on its first turn.
 *
 * ⛔ **"Do not write code" is the load-bearing sentence.** An agent handed a repository and a
 * requirement will start building it, and a planner that builds the first piece itself has spent the
 * expensive context on the cheapest part of the job and left its own split with nothing to do.
 */
function planningInstruction(checkLead: string): string {
  void checkLead
  return [
    'You are PLANNING this work, not doing it.',
    '',
    'Read enough of the repository to be concrete — real file names, real functions, real ' +
      'constraints. Use `ask_human` for anything that changes what gets built; that is what this ' +
      'phase is for, and a question now is far cheaper than three subtasks built on a guess.',
    '',
    'When the requirement is settled, call `task_split` ONCE with the whole plan. Each piece must be ' +
      'completable by an agent that has NOT read this conversation, so its instruction has to carry ' +
      'its own context: what to change, where, and what "done" looks like. The dispatcher treats ' +
      'pieces without dependency edges as parallel work. If your plan says pieces must run or land ' +
      'sequentially, encode that ordering with `depends_on` even when the reason is integration or ' +
      'risk rather than a direct code dependency. Otherwise use `depends_on` only where one piece ' +
      'genuinely needs an earlier piece — an edge you did not need costs a subtask’s wait for nothing.',
    '',
    'The operator approves the whole split before anything is filed, so make each piece legible on a ' +
      'card. Do NOT write code, and do NOT start any of the pieces yourself. After the split ' +
      'returns, stop — you will be started again once every piece has settled.'
  ].join('\n')
}

/**
 * The sentence that closes the loop this project spent t226 falling into.
 *
 * ⛔ **An agent that stops without saying so is indistinguishable from one that is still working.**
 * An ordinary run stays open until `task_complete` arrives — that is the whole of its contract — so
 * a turn that ends any other way leaves the run open, the task reading `running`, the workspace held
 * and the worker slot reserved, for as long as the daemon lives. `await_human` is the tool that says
 * it; this is what makes the agent aware it has one, at the exact moment it would otherwise go quiet.
 *
 * ⭐ Measured on t226, 2026-09-05: the operator answered *"go with option C — I will close it out
 * myself"*, the agent obeyed and stopped, and the board showed the task running for the rest of the
 * evening because nothing it could call meant *"I have stopped"*.
 *
 * ⚠️ Deliberately appended to the sentence that asks for completion rather than offered beside it.
 * Named on its own it reads as an exit, and an agent handed an exit takes it.
 */
/**
 * How to ask, in the one wording every prompt uses.
 *
 * ⛔ **The choices go in `options`, and the sentence says so.** "Offer the options you are choosing
 * between" was all this used to say, and on t235 an agent obliged by writing `A) … B) … C)` into the
 * question *as well as* passing `options` — so when the tool call was mangled on the way out and the
 * options argument was lost, what reached the operator was a wall of prose with a text box under it,
 * answered by hand with the letter `B`. The argument is the part that becomes buttons; the question
 * is the part that becomes prose. Naming which is which costs a clause and is checked by the daemon
 * anyway (see `normaliseAsk`), because a prompt is guidance and the repair has to hold regardless.
 */
const ASK_HUMAN_CLAUSE =
  'If you need a decision from a person, call `ask_human` rather than guessing — pass each choice ' +
  'you are deciding between as an entry in its `options` argument, rather than lettering them out ' +
  'inside the question text, because that argument is what the operator answers in one click. It ' +
  'waits for a real answer.'

const HAND_BACK_CLAUSE =
  ' If the rest genuinely needs a person — a step only they can take, or work they have said they ' +
  'will close out themselves — call `await_human` with the reason instead of simply stopping. ' +
  'Ending your turn without calling one of these leaves the task reading as still running.'

/**
 * The `warmstart-agent` helper, named to an agent that has no MCP but can run it.
 *
 * ⛔ **Beside the text contracts, never instead of them.** The lines stay the agent's fallback, and
 * stay the thing `turnend` reads: a helper that cannot reach the daemon (an unbuilt checkout, a
 * sandbox that changed under us) must leave an agent that can still finish and still ask. So this
 * says *you may run X where you were told to write Y*, inheriting every condition Y was given — a
 * conversation's "only when asked to finish" included.
 *
 * ⚠️ `AGENT_CLI_COMMAND` is the shim's name, and the shim is what `agentCliEnv` puts on PATH.
 * ⚠️ Cold prompts only, like `task_read`'s sentence for MCP agents: it describes the session, and a
 * session that holds the prompt already holds this.
 */
export function agentCliClause(hasProject: boolean): string {
  const cmd = AGENT_CLI_COMMAND
  return (
    `Warmstart shell CLI \`${cmd}\` mirrors MCP (\`${cmd} help\`, \`${cmd} help <tool>\`): ` +
    'tasks (task_read, task_list, task_create, task_resume, task_modify, delegation_status, subtask_brief), ' +
    'projects (project_list, project_add), ' +
    (hasProject ? 'settings (project_settings, project_settings_update), ' : 'settings (project_settings_update), ') +
    'and folders (request_directory, directory_add). ' +
    `Use \`${cmd} task_complete "<summary>"\`, \`${cmd} ask_human "<question>" --option "<choice>"\`, ` +
    `or \`${cmd} await_human "<reason>"\` instead of the text lines; stop when a reply says STOP, ` +
    'and fall back to the lines if unreachable.'
  )
}

/**
 * A split approval that reached nobody live, as the resumed agent receives it (t1232).
 *
 * ⛔ The card id is the whole point: it is the one argument that files exactly what the person saw,
 * and the call that would have returned it is gone. ⚠️ Worded from `capabilities.mcp`, never from an
 * adapter name — an MCP-less agent reaches the same filing through the helper.
 */
export function splitApprovedPrompt(text: string, card: string, mcp: boolean): string {
  const file = mcp
    ? `call \`task_split\` with \`approval: "${card}"\` and no pieces`
    : `run \`${AGENT_CLI_COMMAND} task_split --approval ${card}\``
  return (
    `${text}\n\nThat answers the delegation card ${card}, and nothing has been filed yet. To file ` +
    `exactly the pieces they approved, ${file} — do not send the pieces again — then do what its ` +
    'reply says.'
  )
}

/**
 * Check the branch against its landing target *before* saying the work is done.
 *
 * ⛔ **Completion is a claim about the branch, not about the working tree.** `task_complete` is the
 * one signal that an agent finished, and everything downstream reads it as *this branch is ready to
 * land*. An agent that ran the checks on a branch cut from an older trunk has proved something about
 * a tree nobody will ever merge: the target moved while it worked, and the first thing that finds out
 * is `readMergeability` inside `decideFinish`, long after the turn ended.
 *
 * ⭐ Measured on t363 (2026-09-11): the work was sound, `task_complete` arrived, and the conflict
 * surfaced afterwards from the tool — so the one agent holding the whole context of the change was
 * already gone by the time anything knew there was a merge to resolve. ⚠️ This does not close the
 * race, and is not claimed to: the target can move in the seconds between the check and the landing.
 * It removes the *stale* half — a divergence that was already on disk, unlooked-at, for the length of
 * the run — and leaves `decideFinish` as the backstop it always was.
 *
 * ⚠️ The re-run is the load-bearing half of the clause. A rebase changes the code the checks ran
 * against, so a green result from before it answers for a tree that no longer exists; an agent told
 * to rebase but not to re-check will rebase and report, which is the same claim with extra steps.
 *
 * ⚠️ Named in the same breath as the completion signal, and in that signal's own vocabulary — an
 * MCP-less agent has no `task_complete` and naming it would name a channel it has not got (see the
 * note in `promptFor`).
 */
/**
 * The trunk's version of `integrationClause`: there is nothing to rebase, but a merge or rebase left
 * in progress, or a change left uncommitted, blocks whoever uses this checkout next — and the finish
 * (`decideTrunkFinish`) will ask about both.
 */
function trunkIntegrationClause(mcpLess: boolean, target: string, autoSnapshot = false): string {
  const declare = mcpLess ? 'write the `TASK COMPLETE: ` line' : 'call `task_complete`'
  if (autoSnapshot) {
    return (
      `Immediately before you ${declare}, make sure your change sits cleanly on \`${target}\`, that ` +
      "`jj log -r 'conflicts()'` shows no unresolved stored conflicts, and that your work is described " +
      `on bookmark \`${target}\` (\`jj describe\` + \`jj bookmark set ${target} -r @\`). Do not push ` +
      'unless your task says to — the finish policy decides that, and verifies the trunk first.'
    )
  }
  return (
    `Immediately before you ${declare}, make sure the trunk is on \`${target}\`, that no merge, rebase or ` +
    'cherry-pick is left in progress there, and that every change of yours is committed. Do not push unless your task says to — the ' +
    "finish policy decides that, and verifies the trunk first."
  )
}

function integrationClause(
  target: string,
  hasChecks: boolean,
  mcpLess: boolean,
  autoSnapshot = false,
  branch: string | null = null
): string {
  const declare = mcpLess ? 'write the `TASK COMPLETE: ` line' : 'call `task_complete`'
  if (autoSnapshot) {
    const bookmark = branch ?? '<branch>'
    return (
      `Immediately before you ${declare}, check whether bookmark \`${bookmark}\` has fallen behind or ` +
      `diverged from \`${target}\` as it exists in this checkout (\`jj log\`). Do not fetch or otherwise ` +
      'contact a remote for this check: the landing tool refreshes and measures its own target. If it ' +
      `has diverged, rebase onto the current \`${target}\` (\`jj rebase -b ${bookmark} -d ${target}\`), ` +
      "resolve every stored conflict (`jj log -r 'conflicts()'`), ensure your change is described on " +
      `\`${bookmark}\` (\`jj describe\` + \`jj bookmark set ${bookmark} -r @\`), and re-run ` +
      (hasChecks ? "this project's checks" : 'the validation relevant to what you changed') +
      ' on the rebased revision: a result from before the rebase does not answer for the code after it. ' +
      `Do not ${declare} with unresolved stored conflicts or an undescribed change — that signal says ` +
      'the bookmark is ready to land, and a bookmark with conflicts or uncaptured edits is not.'
    )
  }
  return (
    `Immediately before you ${declare}, check whether this branch has fallen behind or diverged from ` +
    `\`${target}\` as it exists in this checkout. Do not fetch or otherwise contact a remote for this ` +
    `check: the landing tool refreshes and measures its own target. If it has diverged, rebase onto ` +
    `the current \`${target}\` and resolve every conflict yourself, then re-run ` +
    (hasChecks ? "this project's checks" : 'the validation relevant to what you changed') +
    ' on the rebased branch: a result from before the rebase does not answer for the code after it. ' +
    `Do not ${declare} while a conflict is unresolved or a rebase is still in progress — that signal ` +
    'says the branch is ready to land, and a branch that does not rebase cleanly is not.'
  )
}

/**
 * What the planner is told when its pieces have all settled.
 *
 * ⛔ The table of outcomes is prepended by the caller, because "some of them failed" is the normal
 * case and the resolution turn exists precisely to deal with it. A planner woken with no idea what
 * happened would start by re-reading every child's thread at full price.
 */
function resolutionInstruction(
  task: Task,
  checkLead: string,
  commitHygiene: string,
  integration: string
): string {
  // ⛔ Named with their outcomes, because "some of them failed" is the normal case and a planner
  //    woken with no idea what happened would re-read every child's thread at full price to find out.
  const roll = splitChildrenOf(task.id)
    .map((child) => {
      const label = child.titleSummary ?? child.title.split(/\r?\n/)[0] ?? ''
      const why = child.status === 'completed' ? '' : ` — ${child.holdReason ?? 'no reason recorded'}`
      return `  t${child.seq} · ${child.status}${why}: ${label.slice(0, 160)}`
    })
    .join('\n')
  return [
    'Every piece of your plan has settled, and this branch already contains everything they merged ' +
      'into it. Some may have failed — that is why you are here rather than the task simply closing.',
    '',
    'How each piece turned out:',
    roll,
    '',
    'Review the result as a WHOLE: the pieces were built by agents that could not see each other’s ' +
      'work, so the seams between them are where the problems are. Small gaps you fix here. Large ' +
      'ones, or anything that changes what was agreed, ask about with `ask_human`.',
    '',
    'Work to the end without stopping between phases. ' +
      checkLead +
      'When the work is finished, call the MCP tool `task_complete` with a one-line summary. ' +
      commitHygiene +
      (integration ? ' ' + integration : '') +
      HAND_BACK_CLAUSE
  ].join('\n')
}

/**
 * What the organizer is told when every seat has answered.
 *
 * ⛔ **Arbitrating, not competing, and not casting a vote.** Published work is unambiguous on this
 * and it decides the whole shape: a diverse roster dramatically outperforms a homogeneous one under
 * a *judge* and gives **no** advantage under majority voting. An organizer that counts throws away
 * the only thing heterogeneity buys.
 *
 * ⛔ **Every position travels verbatim, labelled with the account and model that wrote it**, next to
 * the citation report. Summarising them here would put a fourth model's paraphrase between the
 * judge and the evidence.
 *
 * ⭐ **Three reports beside each name, and all three are reports rather than penalties**: the
 * citation check (paths that do not resolve), the flip report (from round 2, whether this round
 * cites anything an earlier round did not — the evidence side of a change of position, which is
 * the half of sycophancy a deterministic check can see), and the confidence the seat itself
 * stated, as it stated it. The organizer is told what each can and cannot establish. See
 * `flipReport` for the published work behind the second.
 *
 * ⚠️ The one tool call is named with its two shapes, and the round budget is stated as a fact rather
 * than as a request: the organizer may converge early and may never extend.
 */
function arbitrationInstruction(task: Task, projectRoot: string | null, hasMcp = true): string {
  const seats = seatsOf(task.id)
  const state = task.debate
  const round = state?.round ?? 1
  const rounds = state?.rounds ?? 1
  const positions = seats
    .map((seat, i) => {
      const who = [seat.ranOn ? `account ${seat.ranOn}` : null, seat.ranModel ?? null]
        .filter(Boolean)
        .join(', ')
      const position = lastPositionOf(seat) ?? `(no position — this seat ended ${seat.status}${seat.holdReason ? `: ${seat.holdReason}` : ''})`
      const cites = citationLine(citationReport(position, projectRoot))
      const flip = flipLine(flipReport(agentPositionsFor(seat.id), projectRoot))
      const confidence = statedConfidence(position)
      return [
        `--- Seat ${i + 1} · t${seat.seq}${who ? ` · ${who}` : ''} · stated confidence: ${confidence ?? 'none stated'}`,
        ...(cites ? [`⚠️ Citation check — ${cites}`] : []),
        ...(flip ? [`⚠️ Flip report — ${flip}`] : []),
        position
      ].join(NL)
    })
    .join(NL + NL)

  const preamble = [
    `You are the ORGANIZER of a debate. Round ${round} of at most ${rounds} has just finished, and ` +
      `${seats.length} agents have each answered this question independently:`,
    '',
    task.title,
    '',
    'Their positions, verbatim and unedited:',
    '',
    positions,
    '',
    '⚠️ The citation check and the flip report are reports, never penalties. A path that does not ' +
      'resolve is one of the few things about an argument this tool can establish rather than ' +
      'believe. The flip report says whether a seat cited anything this round that it had not ' +
      'cited before — a position that moved while citing nothing new moved on words alone, which ' +
      'is what sycophancy looks like from outside; a position that held while the evidence went ' +
      'against it is the other failure and the report cannot see it. The stated confidence is the ' +
      'seat’s own words, not a measurement. What to make of each is yours to judge.',
    '',
    'You are arbitrating, not competing, and you are not casting a vote. Weigh the arguments on ' +
      'their evidence, not on who made them or how confidently they were made. ⛔ Where the ' +
      'positions agree because nobody examined the question, say so — agreement is not evidence. ' +
      '⛔ Where a seat changed its position, look for the evidence it names for the change; a seat ' +
      'conceding is not evidence that it was wrong, and the dissent you report has to say what ' +
      'withdrew each dissent that was withdrawn.'
  ]

  if (hasMcp) {
    return [
      ...preamble,
      '',
      'Then call the MCP tool `debate_round` ONCE, in one of its two shapes:',
      round < rounds
        ? '  • `{ continue: true, briefs: [...] }` — one brief per seat, each naming the SPECIFIC ' +
          'disagreement that seat has to address next. Use this while there is a real disagreement ' +
          'worth another round.'
        : `  • continuing is not available: this debate was authorised for ${rounds} round(s) and ` +
          'this was the last one. Converge.',
      '  • `{ converged: true, agreement, dissent, confidence, unresolved }` — the four parts, and ' +
        'a reply missing any of them is refused. ⛔ An empty dissent section is refused: if there ' +
        'genuinely was none, say that in the dissent field and say what was never contested.',
      '',
      `You may converge early — that only ever saves money and needs no permission. You may not ask ` +
        'for more rounds than the operator authorised; the tool will refuse and tell you why.',
      '',
      'Converging raises a card with five choices and BLOCKS until a person answers it. The answer ' +
        'comes back in the tool result and tells you what to do next. Do not guess it, and do not ' +
        'start any work before it arrives.'
    ].join(NL)
  }

  return [
    ...preamble,
    '',
    'You do not have an MCP tool. Emit your decision as a terminal contract block at the END of your response in ONE of the two shapes:',
    '',
    round < rounds
      ? '1. To continue to the next round, end with:\n' +
        'DEBATE ROUND CONTINUE:\n' +
        seats.map((_, i) => `Seat ${i + 1}: <specific brief for seat ${i + 1}>`).join('\n') +
        '\n\nName the SPECIFIC disagreement each seat has to address next. Use this while there is a real disagreement worth another round.'
      : `1. Continuing is not available: this debate was authorised for ${rounds} round(s) and this was the last one. Converge.`,
    '',
    '2. To converge and report the agreement, end with:\n' +
      'DEBATE ROUND CONVERGED:\n' +
      'Agreed: <what was agreed, concretely enough to execute>\n' +
      'Dissent: <who disagreed, with what, and on what grounds — minimum 40 characters>\n' +
      'Confidence: <how confident you are in this agreement, and why>\n' +
      'Unresolved: <what the debate did not settle and what would settle it>\n\n' +
      '⛔ An empty dissent section is refused: if there genuinely was none, say what was never contested.',
    '',
    'You may converge early — that only ever saves money and needs no permission.',
    'Converging records the agreement and pauses for the operator to choose what happens next. Do not start executing or committing.'
  ].join(NL)
}

/**
 * What the organizer is told after the operator has answered the verdict card.
 *
 * ⛔ One paragraph per verdict, and only the one that was chosen — sent into the session that
 * already holds the whole debate, which is the saving this feature is built on.
 */
export function verdictInstruction(verdict: DebateVerdict, checkLead: string, commitHygiene: string, hasMcp = true): string {
  switch (verdict) {
    case 'execute':
      return (
        'The operator chose EXECUTE AS AGREED. The agreement you just reported is the spec — build ' +
        'it, here, in this session. Work to the end without stopping between phases. ' +
        checkLead +
        (hasMcp
          ? 'When the work is finished, call `task_complete` with a one-line summary. '
          : 'When the work is finished, commit what you have and end with a line beginning `TASK COMPLETE: ` followed by a one-line summary. ') +
        commitHygiene
      )
    case 'split':
      return (
        'The operator chose SPLIT THE WORK. Call `task_split` ONCE with the whole plan: two or more ' +
        'concrete pieces, each with a self-contained instruction an agent that has NOT read this ' +
        'debate could carry out. The pieces branch off this task’s branch and merge back into it. ' +
        'After it returns, STOP — you will be started again once every piece has settled.'
      )
    case 'discuss':
      return (
        'The operator chose ASK FOLLOW-UP QUESTIONS. This task is now a conversation: answer what ' +
        'they ask, one turn at a time, and stop after each. You keep this session and everything ' +
        'the debate put in it. Do not call `task_complete` on your own judgement.'
      )
    case 'complete':
      return (
        'The operator chose MARK COMPLETED. The agreement is the result; nothing more is to be ' +
        'built. Call `task_complete` with the agreement as the summary.'
      )
    case 'stop':
      return (
        'The operator chose STOP THE WORK. Stop here. Do not start anything, and do not commit. ' +
        'Every position, round and run is kept.'
      )
  }
}

/**
 * What a conversation is told at the end of every turn, instead of "finish the job".
 *
 * ⛔ **The whole of the difference between this kind and `work`, and it is mostly a subtraction.**
 * The ordinary closing instruction says run to the end, run the checks, commit, squash, report
 * complete — which is exactly right for a task dispatched at 3am and exactly wrong when a person is
 * reading each turn as it lands. Left in place it makes every reply in a conversation end with a
 * landing nobody asked for, and an agent that has been told to commit will commit half-finished work
 * rather than appear to have disobeyed.
 *
 * ⛔ **What is no longer subtracted is the commit itself.** This used to say *do not commit, merge
 * or push*, full stop, because a conversation's only route to a commit was the Commit button. A
 * commit on the agent's own branch costs nothing, risks nothing and is how work survives a
 * preemption — so it is now encouraged whenever it helps, and what stays forbidden is the part that
 * touches somebody else's branch: merging or pushing to the landing target by hand.
 *
 * ⛔ **Landing is a tool call, and only when the person asks.** `land_work` rebases, runs the
 * project's checks and merges or pushes under the project's policy, and the conversation carries on
 * afterwards on the branch it names. Naming it here is what stops the two failure modes at either
 * end: an agent that lands whenever it feels finished, and an agent that has committed everything a
 * person asked for and has no idea how to get it onto `main`.
 *
 * ⛔ **`task_complete` is still named, and is still the only completion signal.** What changes is
 * who decides to send it: the agent is told not to reach for it on its own judgement, because the
 * person it is talking to has a Finish button and that button is the judgement. Leaving the tool
 * unmentioned would be worse than either — see the note in `promptFor` about naming tools an agent
 * has not got, which has the same failure mode in reverse.
 *
 * ⚠️ **Two versions, decided from `capabilities.mcp` and never from an adapter name.** An MCP-less
 * agent has no `land_work` and no `task_complete`; its terminal contract is a line of text, and its
 * route to a landing is a person pressing **Land** after it says the commit is ready. Naming the
 * wrong one would be naming a channel the agent has not got.
 *
 * ⚠️ **Plus a continuation sentence, decided from `capabilities.streamPrompts` (t740).** A `once`
 * session ends with its turn, so nothing can wake it afterwards and a promise to work in the
 * background and report back cannot land — the resting task waits for the person. A `conversation`
 * session stays open, where a command left running in it is the one thing that can (t369).
 */
function conversationInstruction(
  mcpLess: boolean,
  trunk: string | null = null,
  oneShot = false,
  autoSnapshot = false
): string {
  // ⛔ **A trunk conversation has no branch of its own** (t649). It commits straight onto the target
  // in the operator's checkout, so "your own branch" names something that does not exist, and a
  // landing there verifies and pushes rather than rebasing and handing out a next branch.
  // ⛔ **And the target is its to switch back to** (t788): "never switch branches" left t786 unable
  // to reach `main` from a checkout someone had left on `trailer-recut`.
  const commits = autoSnapshot
    ? trunk
      ? `You work directly on \`${trunk}\` in this colocated jj trunk checkout (a detached git \`HEAD\` ` +
        'is normal here), with no separate bookmark of your own: describe your changes ' +
        `(\`jj describe -m "<message>"\` and \`jj bookmark set ${trunk} -r @\`) whenever it helps — never ` +
        'files that were already modified in `@` when you arrived. If working copy `@` is off ' +
        `\`${trunk}\`, start cleanly with \`jj new ${trunk}\` before changing anything; never force or ` +
        'create extra bookmarks, `jj abandon` target commits, or push by hand — a push is the landing’s, below. '
      : 'Working-copy edits in this colocated jj workspace auto-snapshot into `@`: describe your work ' +
        '(`jj describe -m "<message>"` and `jj bookmark set <branch> -r @`) whenever it helps — a ' +
        'described commit on your bookmark is how work survives between turns — but never merge or ' +
        'push to the landing target yourself. '
    : trunk
      ? `You work directly on \`${trunk}\` in the trunk, with no branch of your own: you may commit your own ` +
        'changes there whenever it helps — never files that were already uncommitted when you arrived. ' +
        `If the checkout is on another branch, \`git switch ${trunk}\` back to it (never forced) before you ` +
        'change anything; that switch is yours to make. Never create branches, switch to any other branch, ' +
        'rewrite existing commits, or push by hand — a push is the landing’s, below. '
      : 'You may commit on your own branch whenever it helps — a commit is how work survives between ' +
        'turns — but never merge or push to the landing target yourself. '
  const landing = trunk
    ? 'it runs this project’s checks in the trunk and pushes if the policy pushes, and you carry on ' +
      'in the trunk afterwards. '
    : 'it rebases, runs this project’s checks and merges or pushes per policy, and ' +
      'tells you the new branch to carry on in. '
  return (
    'This is an ongoing conversation, not a one-shot task. Answer what has just been asked and ' +
    'stop there — you will get another turn, so there is no need to finish everything now and no ' +
    'need to leave the work in a shippable state at the end of every turn. ' +
    commits +
    (mcpLess
      ? (autoSnapshot
          ? 'Describe your changes and point your bookmark when you are asked to, and say in your reply that the work is ready; the person '
          : 'Commit when you are asked to, and say in your reply that the work is ready; the person ') +
        'lands it from this thread. ' +
        'Do not end a reply with a line beginning `TASK COMPLETE: ` on your own judgement — that ' +
        'line reports the whole task finished, so write it only if you are told the work is done. ' +
        'If you need a decision from a person, end your reply with a line beginning `NEEDS DECISION:` ' +
        'followed by the question, and stop rather than guessing. If you are choosing between ' +
        'specific options, put each one on its own line directly under it as ' +
        '`- <the option> — <what choosing it means>`, so they can be offered as buttons.'
      : (autoSnapshot
          ? 'When the person asks you to land the work, describe your changes onto your bookmark and then call the MCP tool '
          : 'When the person asks you to land the work, commit it and then call the MCP tool ') +
        '`land_work`: ' +
        landing +
        'Landing does not end this task. ' +
        'Do not call `task_complete` on your own judgement — call it only if you are told the work ' +
        'is done. ' +
        ASK_HUMAN_CLAUSE) +
    ' ' +
    (oneShot
      ? 'This session ends when your turn ends — do not say you will keep working in the background ' +
        'or report back on your own. When you stop, the task waits for the person, and your next ' +
        'turn starts only when they reply.'
      : 'When you stop, the task waits for the person — the only thing that can bring you back ' +
        'without their reply is a command you left running in this session. Do not promise ' +
        'background follow-up you have not left running.')
  )
}

/**
 * Has this conversation been compacted since it was last given this task's prompt and contract?
 *
 * ⛔ **The undo for `resumed`, and the reason the subtraction is safe to make at all.** A compaction
 * replaces the turns an agent was holding with a summary somebody else wrote, and nothing guarantees
 * that summary kept the sentence naming `task_complete`. Both compaction paths land in the same
 * table — the one this tool buys before prompting a revived conversation (`compactOnResume`) and the
 * one the CLI performs on itself when a context fills — so one reading answers for both.
 *
 * ⛔ **Measured against the start of this task's last run in this session**, which is the moment the
 * framing was last sent. Any earlier reference point would answer `true` forever once a conversation
 * had ever compacted; any later one would miss the compaction that happened during the run being
 * continued. ⚠️ Called before `startRun`, so the newest run on this session is the previous one.
 *
 * ⚠️ `false` for a session that has never compacted and for a task that has never run in it — the
 * second is a borrowed conversation, where `resumed` is already false and nothing is withheld.
 */
export function framingLapsed(taskId: string, sessionId: string): boolean {
  const landed = lastCompactionLandedAt(sessionId)
  if (landed === null) return false
  const prior = runsFor(taskId).find((r) => r.sessionId === sessionId)
  return prior ? landed >= prior.startedAt : false
}

/**
 * What replaces the closing contract on a turn into the session that already has it.
 *
 * ⛔ **One sentence rather than nothing, and the difference is the completion signal.** Everything
 * else the contract carries — the checks, commit hygiene, `ask_human`, the hand-back — is guidance
 * the agent is already following, and re-teaching it costs ~200 tokens a turn for an agent that has
 * been reading it since its first. `task_complete` is not guidance: it is the *only* thing that says
 * an agent finished, a clean exit says nothing, and a run that has lost it ends in `awaiting_human`
 * however well the work went. So the naming survives the subtraction and the rest does not.
 *
 * ⚠️ It points at the instructions rather than restating them, which is what keeps it one sentence.
 * The session has them; what it needs is to be told they still apply, because a turn that arrives
 * with a new note and no contract at all is ambiguous about whether the old one was withdrawn.
 *
 * ⚠️ **`integrationClause` is pointed at, not repeated**, and the clause it names is the one whose
 * answer went stale while the session waited: a follow-up arriving hours later is the turn most
 * likely to be sitting behind its target. It is still only *pointed* at, for the reason above — the
 * session read it in full on its first turn — so what this adds is the phrase that keeps *the state
 * this branch has to be in* inside the thing the agent is being told still applies.
 *
 * ⚠️ Two endings, for the same reason `conversationInstruction` has two: an MCP-less agent's terminal
 * contract is a line of text and naming it a tool call would name a channel it has not got.
 */
function resumedAnchor(mcpLess: boolean): string {
  return (
    'Your instructions from the start of this task still apply — including this project’s checks, ' +
    'the state this branch has to be in before you report complete, and how its work is to be ' +
    'finished. ' +
    (mcpLess
      ? 'When the work is finished, end with a line beginning `TASK COMPLETE: ` followed by a ' +
        'one-line summary.'
      : 'When the work is finished, call the MCP tool `task_complete` with a one-line summary.')
  )
}

/**
 * How much of an earlier turn a recap carries, and how much of the prompt the whole recap may be.
 *
 * ⛔ **Bounded, and the bound announces itself.** An agent turn on a real task runs to tens of
 * thousands of characters (t557's revision reply was 8.4 KB), and a task with a dozen of them behind
 * it would put more of its own history into the prompt than the repository it is about. But a recap
 * that silently stops mid-sentence is the t529 failure from the other side, so every trimmed turn is
 * marked *abridged* and the block names the route to the whole thing.
 *
 * ⚠️ A person's turn gets twice an agent's, because it is the instruction and the agent's is the
 * report: the operator's own words are what the successor is being held to, and they are short. The
 * numbers are a judgement, not a measurement — ~12 KB is roughly 3k tokens, which buys a successor
 * the conversation for about the price of one file read.
 */
const RECAP_BUDGET = { human: 4_000, agent: 2_000, total: 12_000 } as const

interface RecapTurn {
  message: TaskMessage
  text: string
  abridged: boolean
}

/** Cut at a line boundary where there is one in the back half, so a turn ends on a whole thought. */
function abridgeTurn(text: string, budget: number): { text: string; abridged: boolean } {
  const trimmed = text.trim()
  if (trimmed.length <= budget) return { text: trimmed, abridged: false }
  const head = trimmed.slice(0, budget)
  const br = head.lastIndexOf('\n')
  return { text: (br > budget / 2 ? head.slice(0, br) : head).trimEnd(), abridged: true }
}

/**
 * The turns of this task's conversation that a **cold** successor was never told.
 *
 * ⛔ **The middle of a conversation is not in the prompt and is not in the new session either.**
 * `outstanding` carries the opening prompt plus whatever is undelivered; everything between them —
 * every follow-up the operator typed and every reply the agent made — was delivered to a session
 * that no longer exists. Measured on t557, 2026-09-19: an operator switched worker twice mid-thread,
 * and the prompt the incoming codex run received was the opening prompt verbatim and nothing else.
 * The two revision instructions it was actually being asked to act on, and the draft it was being
 * asked to revise, were both in the thread and neither reached it.
 *
 * ⛔ **Cold only** — gated on `!resumed`, not on `holdsPrompt`. A resumed session holds these turns
 * in its own transcript, and a *compacted* one holds a summary of them somebody already paid for;
 * replaying the thread into either is the double-charge `outstanding` exists to prevent.
 *
 * ⚠️ Ordered oldest-first, but budgeted newest-first: what a successor most needs is the last thing
 * asked and the last thing done, so the turns that fall off the end are the earliest ones.
 */
export function recapTurns(
  taskId: string,
  carried: ReadonlySet<number>
): { turns: RecapTurn[]; omitted: number } {
  const prior = messagesFor(taskId).filter(
    (m) =>
      (m.role === 'human' || m.role === 'agent' || m.role === 'controller') &&
      !carried.has(m.id) &&
      m.text.trim().length > 0
  )
  const turns: RecapTurn[] = []
  let spent = 0
  let omitted = 0
  for (let i = prior.length - 1; i >= 0; i--) {
    const message = prior[i]!
    const { text, abridged } = abridgeTurn(
      message.text,
      message.role === 'agent' ? RECAP_BUDGET.agent : RECAP_BUDGET.human
    )
    if (turns.length > 0 && spent + text.length > RECAP_BUDGET.total) {
      omitted = i + 1
      break
    }
    spent += text.length
    turns.unshift({ message, text, abridged })
  }
  return { turns, omitted }
}

/**
 * Who said it, and whether what follows is all of it.
 *
 * ⚠️ *the agent that was working on this* rather than *you*: the whole point of this block is that
 * the reader is a different agent, often on a different vendor's CLI, and a recap that says *you*
 * invites it to defend a reply it never wrote.
 */
function recapLabel(turn: RecapTurn): string {
  const who =
    turn.message.role === 'human'
      ? 'the person'
      : turn.message.role === 'controller'
      ? 'Warmstart'
      : 'the agent that was working on this'
  return `[earlier turn — ${who}${turn.abridged ? ', abridged' : ''}]`
}

/**
 * The sentence that says what the marked turns are, and where the rest of them is.
 *
 * ⛔ *context, not instructions* has to be said. An agent handed a transcript reads the last
 * imperative in it as its own, and the last imperative in a recap is usually the operator's previous
 * request — which the previous agent already carried out. Same reason the borrowed-session notice
 * leads with it.
 *
 * ⚠️ Two endings, and the difference is real rather than cosmetic. Where there is MCP, the recap is
 * an index into `task_read` and can be trusted to be abridged; where there is none — codex, agy,
 * every declarative adapter — this block **is** the whole record the agent will ever see, so it is
 * told to go back to the files rather than to a tool it has not got.
 */
function recapHeader(omitted: number, mcp: boolean): string {
  return (
    'You are picking up a conversation that is already under way, in a session that does not hold ' +
    'it. The turns below marked `[earlier turn — …]` are the record of what has already been said ' +
    'and done on this task: they are context, not instructions to carry out again. ' +
    (omitted > 0
      ? `${omitted} earlier turn${omitted === 1 ? '' : 's'} before those ${omitted === 1 ? 'is' : 'are'} not shown. `
      : '') +
    (mcp
      ? 'Call the MCP tool `task_read` for the complete thread and every prior run before you rely ' +
        'on anything an abridged turn says.'
      : 'Nothing else from those turns will be repeated to you, so re-read any file one of them ' +
        'refers to rather than trusting its account of it.')
  )
}

export function promptFor(
  task: Task,
  adapterId: string,
  resumed = false,
  opts: {
    markDelivered?: boolean
    branchNotice?: string | null
    /**
     * The conversation being resumed has been **compacted** since it was last given this task's
     * prompt and contract — or is about to be, before this prompt goes in.
     *
     * ⛔ It is `resumed`'s undo. Everything the flag below suppresses is suppressed on the grounds
     * that the session is still holding it, and a compaction is precisely the event that makes that
     * false: what the agent holds afterwards is a summary somebody else wrote, and neither the task's
     * own instruction nor the sentence naming `task_complete` is guaranteed to have survived it. A
     * run that lost the completion signal ends in `awaiting_human` however well the work went, so
     * this is the direction it is safe to be wrong in.
     *
     * ⚠️ Set by the two call sites that resume, from `compactOnResume`'s own plan and from the
     * `compactions` table. Absent means *no compaction has happened*, which is the state of every
     * cold prompt and the only honest default for a caller that has not looked.
     */
    compacted?: boolean
  } = { markDelivered: true }
): BuiltPrompt {
  const parts: string[] = []
  const workspace: string[] = []
  const attachments: Attachment[] = []
  if (opts.branchNotice) {
    workspace.push(opts.branchNotice)
  }

  // ⛔ **Two questions, not one, and they have different answers.** `holdsPrompt` asks whether this
  // conversation already contains what the task was asked to do; `holdsContract` asks whether it is
  // already running under the contract this turn wants. They came apart the moment Commit was added
  // to a conversation: that session holds every word of the chat *and* has just had the contract it
  // was working under withdrawn, so the prompt is redundant there and the closing instruction is not.
  //
  // ⚠️ A compaction answers `false` to both, which is what makes it safe to withhold anything at all.
  const holdsPrompt = resumed && !opts.compacted
  // ⛔ A conversation carrying a real level is not an open conversation any more, and the contract it
  // is holding is the wrong one. ⚠️ **Neither button writes a level now** — Commit asks, Land lands,
  // and both leave `finish_policy` on `inherit` so the thread stays open — so the only thing that
  // reaches this today is an operator setting the task's own **finish** dropdown, which is them
  // saying the conversation is to be finished like a work task. `isOpenConversation` is still the
  // one flag that says which contract a turn runs under, so a task that has left it is told the new
  // contract in full rather than being left under the one it was given.
  const contractWithdrawn = task.kind === 'conversation' && !isOpenConversation(task)
  const holdsContract = holdsPrompt && !contractWithdrawn

  const project = task.projectId ? getProject(task.projectId) : null
  // ⛔ **Where this project keeps its orientation, said once per conversation and never again.** An
  // agent opening on an empty state guesses at what to read, and the guess is expensive: it greps,
  // it opens the wrong three files, and on a repository that keeps `AGENTS.md` it does all of that
  // beside the page that would have answered it. ⚠️ `!holdsPrompt` is the same gate the task's own
  // instruction uses, which is the whole point — a session already carrying this task's context has
  // already read this, and orientation is worth exactly one telling. See `orientation.ts`.
  if (!holdsPrompt) {
    const cold = coldStartBlock(project)
    if (cold) workspace.push(cold)
  }

  // ⚠️ The first prompt-bearing message is the task's own prompt and is restated: a fresh session after a
  // preemption has no idea what it was asked to do. Everything after it is a *note*, and a note
  // typed into a live session was already answered there - repeating it would charge for it twice and
  // leave the agent unsure what is still outstanding.
  //
  // ⛔ Except into a resumed conversation, which is the one case where the reason above does not
  // hold: that session has the original prompt in its own history and everything it did about it.
  // Restating it there reads as being asked to do the work a second time, which is the failure the
  // delivery bookkeeping exists to prevent - it would just be arriving through the one message the
  // bookkeeping deliberately exempts.
  //
  // ⛔ **An outcome event is never "in the session", even the one that is being resumed.** These
  // `system` entries — a landing that failed, a finish that stopped short of landing — are written
  // by the daemon *after* the agent's turn already ended, into the thread and nothing the CLI reads.
  // `holdsPrompt`/`resumed` answers "does this session's own transcript already hold it", which a
  // landing failure never can: no live process was there to receive it. Reassigning to a new agent
  // was measured losing exactly this (the run that reported why the last attempt failed), because the
  // ordinary filter below keeps only `human`/`controller` messages and the first `agent` one.
  // ⚠️ Delivery-tracked like everything else — `outstanding` still gates these on `deliveredAt`, so
  // one already carried into a run does not repeat on the next.
  const OUTCOME_EVENTS: readonly MessageEvent[] = ['landing.failed', 'finish.held']
  // ⭐ Delegation's two notes to the agent (t704): how its pieces came back, and the person
  //    switching delegation on or off. Delivery-tracked the same way, and sent as themselves —
  //    they are addressed to this agent, not reports "from an earlier run".
  const DELEGATION_EVENTS: readonly MessageEvent[] = ['delegation.settled', 'delegation.toggled', 'delegation.brief']
  const caps = adapter(adapterId).info.capabilities
  const hasMcp = caps.mcp
  const hasAgentCli = Boolean(caps.agentCli)
  const thread = messagesFor(task.id).filter(
    (m, i) =>
      m.role === 'human' ||
      m.role === 'controller' ||
      (m.role === 'agent' && i === 0) ||
      (m.role === 'system' && m.event !== null && OUTCOME_EVENTS.includes(m.event)) ||
      (m.role === 'system' && m.event !== null && DELEGATION_EVENTS.includes(m.event))
  )
  const outstanding = thread.filter((m, i) => (i === 0 && !holdsPrompt) || m.deliveredAt === null)
  // ⛔ **A follow-up typed into a conversation that is still live is sent as it was typed, and
  // nothing else.** Measured on t260: a person asked a question, the agent answered, they asked the
  // next thing — and what reached the session was their opening prompt again on top, their new
  // sentence in the middle, and the whole conversation contract underneath, every turn. All three
  // pieces exist for a session that does *not* already have them; this one does, in its own history,
  // because it is the same session that read them the first time. Restating the opening prompt reads
  // as being asked to do that work again, and re-appending the contract spends tokens re-teaching an
  // agent something it is already following.
  //
  // ⛔ **And an ordinary task is the same session and the same problem**, which this missed until
  // t286. `work` is by far the commonest kind and every warm continuation of one — a note typed into
  // a running task, a reply that restarts a rested one — arrived with the title on top and the whole
  // closing contract underneath, into a session that had been reading both since its first turn. What
  // changed here is only *which kinds* the subtraction applies to; the reason was never conversation-
  // specific. What an ordinary task gets in its place is one sentence, `RESUMED_ANCHOR` — see there
  // for why it is not nothing.
  //
  // ⚠️ Narrow on purpose: `resumed` is false for a fresh session after a preemption and false for a
  // borrowed one, and both of those genuinely need the prompt and the contract — see the notes on
  // those two call sites. This is the same-session case alone.
  const followUp = holdsContract && outstanding.length > 0

  // ⛔ **The conversation a cold successor was never told.** See `recapTurns` for the measurement.
  // The recap is history; newly delivered messages are the current request. Keep each group in
  // thread order, with the current request last so an old imperative never looks newest.
  const { turns: recap, omitted: recapOmitted } = resumed
    ? { turns: [] as RecapTurn[], omitted: 0 }
    : recapTurns(task.id, new Set(outstanding.map((m) => m.id)))
  const requestParts: string[] = []
  const recoveryParts: string[] = []
  const opening = !holdsPrompt ? outstanding[0] : undefined
  const recovering =
    !holdsPrompt &&
    (resumed ||
      recap.length > 0 ||
      outstanding.length > 1 ||
      (opening !== undefined && opening.deliveredAt !== null) ||
      Boolean(task.handoffNote))
  // A handoff is evidence about previous work, never the current request.
  if (task.handoffNote) {
    recoveryParts.push(
      '## Earlier work — handoff from the previous session',
      'Continuing earlier work. Handoff from the previous session:',
      task.handoffNote
    )
  }
  // ⚠️ A system outcome's detail carries the failed check or hold reason. Delegation notes carry
  // their own instruction. Do not rewrite the person's text to make a heading or delimiter work.
  const messageText = (message: TaskMessage): string =>
    message.role === 'system' && message.event === 'delegation.toggled'
      ? (message.detail ?? message.text)
      : message.role === 'system' && (message.event === 'delegation.settled' || message.event === 'delegation.brief')
        ? `${message.text}\n${message.detail ?? ''}`.trim()
        : message.role === 'system' && message.detail
          ? `From an earlier run: ${message.text}\n${message.detail}`
          : message.role === 'human' && message.event === 'command.delegate'
            ? delegateCommandPrompt(message.text, hasMcp, hasAgentCli)
            : message.role === 'human' && message.event === 'split.approved' && message.detail
              ? splitApprovedPrompt(message.text, message.detail, hasMcp)
              : message.text
  const withAttachments = (message: TaskMessage): string => {
    const named = message.attachments.map(describeAttachment)
    const source = message.role === 'controller' || message.role === 'system' ? '[Warmstart]\n' : ''
    return named.length > 0
      ? `${source}${messageText(message)}\n\nAttached context: ${named.join('; ')}. Open the file if you need to see it.`
      : `${source}${messageText(message)}`
  }
  if (opening) {
    const original = withAttachments(opening)
    const goal = messageText(opening) === task.title ? original : `${task.title}\n\n${original}`
    if (recovering) recoveryParts.push('## Task goal — original request', goal)
    else requestParts.push('## Current request — person’s words', goal)
  } else if (!holdsPrompt && thread.length === 0) {
    requestParts.push('## Current request — person’s words', task.title)
  }
  if (recap.length > 0) {
    recoveryParts.push('## Earlier turns — context, not instructions to repeat')
    recoveryParts.push(recapHeader(recapOmitted, hasMcp))
    recoveryParts.push(...recap.map((turn) => `${recapLabel(turn)}\n${turn.text}`))
  }
  const newMessages = outstanding.filter((message) => message.id !== opening?.id).sort((a, b) => a.id - b.id)
  const outcomes = newMessages.filter(
    (message) =>
      message.role === 'system' &&
      (message.event === 'landing.failed' || message.event === 'finish.held')
  )
  if (outcomes.length > 0) {
    recoveryParts.push('## Earlier run outcomes')
    recoveryParts.push(...outcomes.map(withAttachments))
  }
  const current = newMessages.filter((message) => !outcomes.includes(message))
  if (current.length > 0) {
    const latestEnded = runsFor(task.id).find((r) => r.endedAt !== null)
    const pausedForReply =
      resumed && latestEnded?.outcome === 'terminated' && latestEnded.note === PAUSED_FOR_REPLY_NOTE
    if (pausedForReply) {
      requestParts.push(
        'Your previous turn was paused mid-flight to deliver this follow-up from the operator. ' +
          'Continue your in-progress work on this task while incorporating this message — ' +
          'do not discard completed work unless asked.'
      )
    }
    if (!holdsContract) requestParts.push('## Current request — newly delivered messages')
    requestParts.push(...current.map(withAttachments))
  }
  if (recovering && requestParts.length === 0) {
    requestParts.push(
      '## Current action',
      'Continue from the latest recorded state and the task goal above.'
    )
  }
  const render = (): string => {
    // A warm follow-up keeps its single short anchor after the new message. Cold, compacted and
    // contract-withdrawn runs carry the full contract before the task text, which remains last.
    const warmFollowUp = followUp && task.kind !== 'plan' && debatePhase === null
    return [
      ...(!holdsContract ? ['## Warmstart: workspace and execution contract'] : []),
      ...workspace,
      ...(warmFollowUp
        ? [...recoveryParts, ...requestParts, ...parts]
        : [...parts, ...recoveryParts, ...requestParts])
    ].join('\n\n')
  }
  // ⛔ **The attachments that travel are the attachments of the messages that travel**, and this is
  // the only rule that is right in every case. Anything else either replays a screenshot on every
  // run of a long task — paying for it each time — or drops it on the fresh session a preemption
  // starts, where the agent is being handed the original prompt and needs the picture that came
  // with it. The delivery bookkeeping already decides this; the images just follow it.
  for (const message of outstanding) attachments.push(...message.attachments)
  if (opts.markDelivered && outstanding.length > 0) {
    markDelivered(outstanding.map((m) => m.id))
  }

  // ⛔ **The absolute path goes in the text on every adapter, including the ones that also get the
  // bytes.** It costs ~20 tokens, all three CLIs read a PNG off disk with their own view tool
  // (measured 2026-08-31, agy included), and it is what rescues a run whose inline block a vendor
  // update quietly stopped accepting. On antigravity, which cannot be sent bytes at all, it is not
  // a fallback — it is the whole channel.
  // Attachment paths are rendered beside the message that carried each one above.

  // ⛔ **A grant the agent is never told about is a grant it does not have.** `grantedDirsFor`
  // widens the sandbox for every folder attached to this task or to one of its ancestors, but the
  // argv says nothing an agent reads — so a piece filed by a planner that held the grant arrives
  // able to write somewhere it has no reason to look. ⚠️ Only the directories the attachment
  // sentence above does not already name, and only on a cold prompt, for `coldStartBlock`'s reason:
  // a session already holding this task's context was told this when it opened.
  //
  // ⛔ **And how to get one, because an agent refused a write outside its workspace otherwise has
  // nowhere to go.** Measured on t469, 2026-09-15: codex asked the operator for write access, the
  // operator answered, and no answer they could type widened a sandbox — the run was abandoned and
  // the work redone on another worker. The route differs by adapter because the *channel* does: one
  // tool call where there are tools, and the decision contract where there are none. ⚠️ Both are one
  // sentence on a cold prompt only, for the same reason the grants above are.
  if (!holdsPrompt) {
    const named = new Set(attachments.filter((a) => a.kind === 'folder').map((a) => a.file))
    const unnamed = grantedDirsFor(task.id).filter((dir) => !named.has(dir))
    if (unnamed.length > 0) {
      parts.push(
        `Directories outside this workspace you have been granted: ${unnamed.join('; ')}. ` +
          'You may read and write there; nothing else outside the workspace is granted.'
      )
    }
    const caps = adapter(adapterId).info.capabilities
    parts.push(
      caps.mcp
        ? 'If the work needs a directory outside this workspace, call `request_directory` with its full ' +
            'absolute `path` and `reason` (or `directory_add` to create a missing folder) instead of asking ' +
            'the operator to attach it manually — Warmstart auto-approves in Trust mode or shows a quick ' +
            'Yes/No card in Confirm mode (pass `state` to carry context across the restart).'
        : caps.agentCli
          ? `If the work needs a directory outside this workspace, run \`${AGENT_CLI_COMMAND} request_directory <abs-path> --reason "<why>"\` ` +
              '(or `directory_add` to create a missing folder) instead of asking the operator to attach it ' +
              'manually — Warmstart auto-approves in Trust mode or shows a quick Yes/No card in Confirm mode ' +
              '(pass `--state` to carry context across the restart).'
          : 'If the work needs a directory outside this workspace and a read or write there is ' +
              'refused, do not work around it: end your reply with `NEEDS DECISION:` naming the full ' +
              'absolute path and why, and stop. The person can attach that folder to this task, and ' +
              'your next run gets it — no answer they type can widen the sandbox this run is in.'
    )
  }

  // ⛔ Only name tools this adapter actually gets. `mcp: false` means the daemon spawns it with no
  // MCP server at all - true for Antigravity, whose `agy mcp add` registers globally and so cannot
  // carry the per-session identity the tools need, and true for every declarative adapter.
  //
  // ⚠️ Telling an agent to call a tool it does not have is not a harmless surplus sentence. It is
  // the last instruction in the prompt, so it is what the agent tries to do when it believes it has
  // finished: it hunts for `task_complete`, cannot find it, and burns turns deciding what to do
  // instead - the same trap as `claude -p /usage`, from the other side. And it can never succeed,
  // because `task_complete` is the *only* signal that an agent finished, so every run on such an
  // adapter ends in `awaiting_human` no matter how well the work went.
  //
  // ⚠️ `awaiting_human` remains the honest answer here, and this does not change that: without the
  // tool there is genuinely no signal, and inventing one from a clean exit would be the guess this
  // project refuses to make. What changes is that the operator is told *why* the hand-off is
  // structural rather than being left to read it as the agent having failed.
  const { policy } = resolveFinishPolicy(task, project)
  const checks = policyVerifies(policy) && project ? checkCommandsFor(project) : []
  // Keep a task branch reviewable and cheap to rebase. This is conditional: a branch can legitimately
  // carry separate commits when it contains independently useful work, and the agent must never
  // rewrite anything that is already on the landing target.
  // ⛔ **Except where nothing lands.** A `report-only` task (every debate seat) was handed the same
  //    squash, rebase and — on an MCP-less adapter — "commit what you have" clauses as work that
  //    lands, directly contradicting the seat prompt's "do not commit". Anything such a task commits
  //    can only become a loose end, and `decideFinish` now refuses to call it done until it is gone.
  const reportsOnly = policy === 'report-only'
  // ⛔ **A trunk task has no branch, so the branch clauses are the wrong instructions.** Squashing
  // "commits ahead of this task branch's landing target" and rebasing onto it would, in the trunk, be
  // rewriting the target itself. `trunkArrivalNotice` says where it is; this says how to finish there.
  const autoSnapshot = Boolean(project && driverFor(project)?.capabilities.autoSnapshot)
  const inTrunk = project !== null && resolveWorkspaceMode(task, project).mode === 'trunk'
  const trunkTarget = inTrunk ? landingTargetFor(task, project) : null
  const commitHygiene = (inTrunk
    ? reportsOnly
      ? 'This task reports on its thread and changes nothing: do not commit, and leave the trunk exactly as you found it.'
      : autoSnapshot
      ? `You are working directly on \`${trunkTarget}\` in a colocated jj trunk checkout (a detached git \`HEAD\` is normal here). ` +
        `If \`@\` is off \`${trunkTarget}\`, start cleanly with \`jj new ${trunkTarget}\`. Describe your own changes ` +
        `(\`jj describe -m "<message>"\` and \`jj bookmark set ${trunkTarget} -r @\`), never files already uncommitted ` +
        'when you arrived. Do not create extra bookmarks, rewrite or squash target commits, `jj abandon` target history, ' +
        'force-push, stash or reset.'
      : `You are committing directly on \`${trunkTarget}\` in the trunk. If the checkout is on another ` +
        `branch, \`git switch ${trunkTarget}\` first, never forced. Commit only your own changes, never files ` +
        'that were already uncommitted when you arrived. Do not create branches, switch to any other ' +
        'branch, rewrite or squash existing commits, force-push, stash or reset.'
    : reportsOnly
    ? 'This task reports on its thread and lands nothing: do not commit, and leave the branch and ' +
      'the working tree exactly as you found them.'
    : autoSnapshot
    ? 'Working-copy edits in this colocated jj workspace auto-snapshot into `@`. Before finishing, describe your change ' +
      '(`jj describe -m "<message>"`) and ensure your task bookmark points to it (`jj bookmark set <branch> -r @`, or ' +
      '`jj commit -m "<message>"` then `jj bookmark set <branch> -r @-`); collapse multi-commit task work with `jj squash` ' +
      'where safe. Do not `jj abandon` or rewrite commits already on the landing target, force-push, or use a destructive reset.'
    : 'When committing, if two or more commits ahead of this task branch’s landing target all belong ' +
      'to this task, squash them into one coherent commit where safe. Do not rewrite commits already ' +
      'on the landing target, force-push, or use a destructive reset.'
  ) + (reportsOnly ? '' : upstreamClause(project))

  // ⛔ **Only where there is a branch and a target to be behind**, which is `vcs: 'git'` and nothing
  // else. A non-git project is a pool of one over its own directory (`policyFor`), so there is no
  // rebase to ask for and the clause would be an instruction the agent cannot carry out — the same
  // failure as naming a tool it has not got, one paragraph up. ⚠️ Not gated on the finish policy:
  // `commit-only` and `await-human` leave the branch where the agent put it, and a branch a person
  // will land by hand later is exactly the one that must not be handed over mid-conflict.
  //
  // ⚠️ **Who re-runs the checks is not the same question on a one-turn CLI.** A
  // `streamPrompts: 'once'` adapter is told, further down, that the tool runs this project's checks
  // outside its sandbox after it commits — so naming them again here would contradict that in the
  // one turn it has. It is still asked to rebase and to re-validate; what changes is that the clause
  // points at *the validation relevant to what you changed* rather than at a list somebody else runs.
  const toolRunsChecks = adapter(adapterId).info.capabilities.streamPrompts === 'once'
  const integration =
    project && projectUsesGitBranches(project) && !reportsOnly && inTrunk
      ? trunkIntegrationClause(
          !adapter(adapterId).info.capabilities.mcp,
          trunkTarget ?? landingTargetFor(task, project),
          autoSnapshot
        )
      : project && projectUsesGitBranches(project) && !reportsOnly
      ? integrationClause(
          landingTargetFor(task, project),
          checks.length > 0 && !toolRunsChecks,
          !adapter(adapterId).info.capabilities.mcp,
          autoSnapshot,
          task.branch
        )
      : ''

  // ⛔ **A plan task's closing instruction is a different instruction**, and it is selected on
  // `task.kind` — which is a domain fact, not a mode name. (The rule this codebase enforces against
  // branching on a name is about adapters and objectives, which are *data*; what kind of thing a task
  // is is not.) Phase 1 delegates and stops; phase 2 reviews what came back and finishes.
  const planPhase = task.kind === 'plan' ? planPhaseOf(task) : null
  // ⭐ Named only where it applies (t704): `task_split` is registered for every session, and this is
  //    what tells a work task or a conversation it may use it. ⚠️ A git project only — a delegated
  //    piece comes back as a branch to merge, and there is nothing to merge without one.
  const mayDelegate = projectUsesGitBranches(project) && !isIntegrationParent(task) && delegationRefusal(task) === null
  // ⛔ Same rule, same reason: what kind of thing a task is is a domain fact, not a mode name. The
  // organizer arbitrates on `arbitrating` and does the work the operator chose on `executing`.
  const debatePhase = debatePhaseOf(task)

  if (adapter(adapterId).info.capabilities.mcp) {
    // ⚠️ This belongs only in the first prompt. `task_read` is a recovery route for recorded context,
    // not an instruction to spend tokens re-reading a thread the live session already holds.
    if (!holdsPrompt) {
      parts.push(
        'Warmstart gives you the MCP tool `task_read` (pass `task` to read another task within or across projects), ' +
          '`task_list`, `task_resume`, `task_modify`, ' +
          '`project_list`/`project_add`, `project_settings`/`project_settings_update`, `request_directory`/`directory_add`, ' +
          '`task_create`, `delegation_status`, and `subtask_brief`. Use them directly instead of asking the operator.'
      )
    }
    // ⛔ The completion mode changes what "finished" means, so it belongs in the same sentence
    // as `task_complete` rather than somewhere earlier in the prompt. ⚠️ `ask_human` is offered
    // in **both** modes: stopping for a decision that changes what you build is never the thing being
    // discouraged, and an autonomous agent that guessed instead would be the failure this all exists
    // to prevent.
    const checkpointed =
      resolveCompletionMode(
        task,
        task.projectId ? getProject(task.projectId) : null,
        settings().completionMode
      ).mode === 'checkpointed'
    const checkLead =
      checks.length > 0 && !toolRunsChecks
        ? `Before reporting complete, run this project's checks (${checks.map((c) => `\`${c}\``).join(', ')}) and ensure they pass. `
        : ''
    if (isOpenConversation(task)) {
      // ⚠️ Withheld only on a follow-up into the session that was already told it — see `followUp`.
      if (!followUp) {
        parts.push(
          conversationInstruction(
            false,
            trunkTarget,
            adapter(adapterId).info.capabilities.streamPrompts === 'once',
            autoSnapshot
          )
        )
        if (mayDelegate) parts.push(delegationClause(true))
      }
    } else if (planPhase === 'planning') {
      parts.push(planningInstruction(checkLead))
    } else if (planPhase === 'resolving') {
      parts.push(resolutionInstruction(task, checkLead, commitHygiene, integration))
    } else if (debatePhase === 'arbitrating') {
      parts.push(arbitrationInstruction(task, project?.root ?? null))
    } else if (debatePhase === 'executing' && task.debate?.verdict) {
      parts.push(verdictInstruction(task.debate.verdict, checkLead, commitHygiene))
    } else if (followUp) {
      // ⚠️ One sentence where the whole contract used to be. See `RESUMED_ANCHOR`.
      parts.push(resumedAnchor(false))
    } else
    parts.push(
      (checkpointed
        ? 'Work in phases. At each phase boundary call the MCP tool `checkpoint` with what you have ' +
          'done and what you propose to do next, and wait for the answer before starting the next ' +
          'phase. When every phase is done, ' +
          (checkLead ? checkLead.toLowerCase() : '') +
          'call `task_complete` with a one-line summary. '
        : 'Work to the end without stopping between phases. ' +
          checkLead +
          'When the work is finished, call the MCP tool `task_complete` with a one-line summary. ') +
        commitHygiene + (integration ? ' ' + integration : '') + ' ' + ASK_HUMAN_CLAUSE +
        HAND_BACK_CLAUSE +
        (mayDelegate ? ' ' + delegationClause(false) : '')
    )
  } else {
    // ⛔ The options are asked for in the same breath as the question, because the operator's side
    // of this is a card with buttons on it. A question whose choices are written into the sentence -
    // *"(Option A) ... (Option B)"*, which is what antigravity did on t63 - arrives answerable only
    // in prose, and nothing here will guess the choices back out of it.
    const checkLead =
      checks.length > 0 && !toolRunsChecks
        ? `Before finishing, run this project's checks (${checks.map((c) => `\`${c}\``).join(', ')}) and ensure they pass cleanly. `
        : ''
    // ⛔ The same subtraction as above, in the vocabulary this adapter was given. An MCP-less agent's
    // terminal contract is a line of text rather than a tool call, so a conversation has to be told
    // not to write that line rather than not to call that tool — but it still has to be told what
    // the line *is*, because being asked to finish is a thing that can happen to it later.
    // ⚠️ `followUp` withholds even the conversation wording, for the reason given where it is
    // computed: the session it is going to has already been told it and has not stopped since. An
    // ordinary task gets the one-sentence anchor in its place, in this adapter's vocabulary — the
    // line, not the tool call, because naming the wrong channel is the failure the note above
    // describes.
    if (followUp) {
      if (!isOpenConversation(task)) parts.push(resumedAnchor(true))
    } else if (debatePhase === 'arbitrating') {
      parts.push(arbitrationInstruction(task, project?.root ?? null, false))
    } else if (debatePhase === 'executing' && task.debate?.verdict) {
      parts.push(verdictInstruction(task.debate.verdict, checkLead, commitHygiene, false))
    } else {
      parts.push(
      isOpenConversation(task)
        ? conversationInstruction(
            true,
            trunkTarget,
            adapter(adapterId).info.capabilities.streamPrompts === 'once',
            autoSnapshot
          )
        : checkLead +
        (reportsOnly
          ? 'When the work is finished, end'
          : autoSnapshot
            ? 'When the work is finished, describe your changes onto your bookmark and end'
            : 'When the work is finished, commit what you have and end') +
        ' with a line beginning `TASK COMPLETE: ` ' +
        'followed by a one-line summary of what changed. ' + commitHygiene +
        (integration ? ' ' + integration : '') +
        ' If you need a decision from a person, end your reply with a line beginning ' +
        '`NEEDS DECISION:` followed by the question, and stop rather than guessing. If you are ' +
        'choosing between specific options, put each one on its own line directly under it as ' +
        '`- <the option> — <what choosing it means>`, so they can be offered as buttons. ' +
        'If multiple options can be chosen (checkboxes), indicate that with `NEEDS DECISION: [multi] <question>` ' +
        'or include `(multi-select)` / `(select all that apply)` in the question.'
      )
      if (mayDelegate && adapter(adapterId).info.capabilities.agentCli) {
        parts.push(delegationClause(isOpenConversation(task), true))
      }
    }
    // ⛔ `capabilities.agentCli`, never an adapter name. See `agentCliClause`.
    if (adapter(adapterId).info.capabilities.agentCli && !holdsPrompt) {
      parts.push(agentCliClause(Boolean(project)))
    }
  }

  // ⛔ **A conversation or debate arbitration stops here, and skipping the block below is the point rather than an
  // omission.** What follows tells a `streamPrompts: 'once'` CLI that it gets one turn and must
  // commit everything in it — the exact instruction a conversation or debate round exists to withhold.
  if (isOpenConversation(task) || debatePhase === 'arbitrating') {
    return { text: render(), attachments }
  }

  // ⛔ A `streamPrompts: 'once'` CLI gets its landing instruction **here or never**. The
  // `ask-agent` finish - *tell the still-live agent to commit* - requires a live session, and such a
  // process exits the instant its one turn ends. That is structural, not unlucky: measured on t56,
  // 2026-08-30, where the instruction was composed, could not be sent, and the task rested with two
  // uncommitted files it had been told to commit only in the vaguest terms.
  //
  // ⚠️ Deliberately narrow. A `conversation` adapter may still be reachable afterwards, and
  // whether Antigravity's print-mode process outlives its turn has **not been measured** - so it
  // keeps the existing behaviour rather than being guessed at.
  if (adapter(adapterId).info.capabilities.streamPrompts === 'once') {
    const project = task.projectId ? getProject(task.projectId) : null
    // ⛔ Through `resolveFinishPolicy`, never by reading `landing.finishInstruction` directly.
    // That field is defined as *what a `custom` finish tells the agent*, and the resolver is the
    // one place that gate lives - it returns an instruction only when the resolved policy really
    // is `custom`. Read raw, it fired under every policy: measured on t56, 2026-08-30, where a
    // project on `commit-and-merge` sent codex *"Run /commit and follow every one of its six
    // steps. Do not push."* - a Claude Code skill codex has not got, whose sixth step **is** the
    // push the same sentence forbids. Two contradictions and a dead command, in the one turn the
    // agent had.
    const { policy, instruction } = resolveFinishPolicy(task, project)
    // ⛔ The plain fallback says what the *resolved policy* actually wants, rather than "commit"
    // and nothing else. Silence about pushing is not neutral: the agent has to guess, and t56's
    // operator had written "Do not push" by hand precisely because the prompt would not say it.
    // Only the two policies that want a remote ask for one.
    const pushes = policy === 'commit-and-push' || policy === 'pull-request'
    // ⚠️ And a task that lands nothing is not told to commit here either — see `reportsOnly`.
    const plain = reportsOnly
      ? commitHygiene + ' Nothing will ask you again.'
      : autoSnapshot
      ? 'Describe every change you made' +
        (task.branch ? ` and point bookmark \`${task.branch}\` at it (\`jj describe -m "<message>"\` and \`jj bookmark set ${task.branch} -r @\`)` : ' (`jj describe -m "<message>"`)') +
        ' before your turn ends. ' +
        commitHygiene +
        ' ' +
        (pushes
          ? 'Then push it (`jj git push` / `git push`) — nothing will do that for you afterwards.'
          : 'Do not push; the tool takes it from there. Nothing will ask you again.')
      : 'Commit everything you change' +
        (task.branch ? ` on \`${task.branch}\`` : '') +
        ' before your turn ends. ' +
        commitHygiene + ' ' +
        (pushes
          ? 'Then push it — nothing will do that for you afterwards.'
          : 'Do not push; the tool takes it from there. Nothing will ask you again.')
    parts.push(
      'You get one turn and no follow-up, so finish the job in it. ' + (instruction ?? plain)
    )

    // ⛔ Say who runs the checks, because the agent cannot find out and guessing costs it the turn.
    // `runChecks` executes this list in the **daemon**, outside whatever sandbox the worker is in.
    // Measured on t56, 2026-08-30: codex ran `npm test` itself under `--sandbox workspace-write`,
    // was denied the WMI query one test needed, could not tell a denied query from a regression it
    // had caused, and stopped to ask about a suite that passes unsandboxed on the same machine.
    //
    // ⚠️ Only when the policy actually verifies *and* commands are declared. On any other level, or
    // an empty list, nothing runs them afterwards and telling the agent otherwise would be a lie
    // that talks it out of the only checking anybody does.
    const checks = policyVerifies(policy) && project ? checkCommandsFor(project) : []
    if (checks.length > 0) {
      parts.push(
        'You do not have to run this project’s checks yourself: after you commit, the tool runs ' +
          `${checks.map((c) => `\`${c}\``).join(', ')} outside your sandbox and reports the ` +
          'result. Run what you need to be confident in the change, but a command that fails ' +
          'because your environment forbids it is not a reason to stop — say so and commit.'
      )
    }
  }
  return { text: render(), attachments }
}

/**
 * What an agent is told about the repository its project contributes to (t903).
 *
 * ⛔ The tool can refuse its *own* pull request on somebody else's repository; it cannot stop an
 * agent running `gh pr create` or `git push upstream` in its shell. So the agent is told, in the
 * same sentence as the rest of how to commit. Empty on a project that is simply the operator's own.
 */
export function upstreamClause(project: Project | null): string {
  if (!project || !projectUsesGitBranches(project)) return ''
  const policy = policyFor(project)
  if (policy.upstreamRemote) {
    return (
      ` Never push to the \`${policy.upstreamRemote}\` remote or open a pull request on it yourself ` +
      '(no `gh pr create`): it is somebody else’s repository, and a person sends work there from ' +
      'Warmstart after seeing what goes.' +
      // ⚠️ Named so an agent does not try to keep them out of upstream by hand — or put them in a
      // file the upstream shares, where they would travel (t907).
      (policy.forkOnly.length > 0
        ? ` These paths are this fork’s own and are left out of what goes: ${policy.forkOnly.map((p) => `\`${p}\``).join(', ')}.`
        : '')
    )
  }
  if (policy.pushRemote) {
    return (
      ' Never push to origin or open a pull request yourself (no `gh pr create`): origin is the ' +
      'repository this project contributes to, and what reaches it is a person’s decision.'
    )
  }
  return ''
}

/**
 * A slash-command message as it is delivered into a **live** session (t704).
 *
 * ⚠️ The same wrapper `promptFor` applies to an undelivered one, asked of the adapter the task last
 * ran on — which is the session a live delivery reaches. `capabilities.mcp`, never an adapter name.
 */
export function commandPromptFor(taskId: string, command: ThreadCommandId, text: string): string {
  const adapterId = runsFor(taskId)[0]?.adapterId ?? null
  let mcp = true
  let agentCli = false
  try {
    if (adapterId) {
      const caps = adapter(adapterId).info.capabilities
      mcp = caps.mcp
      agentCli = Boolean(caps.agentCli)
    }
  } catch {
    // An adapter this build no longer has: the tool wording is the conservative guess.
  }
  switch (command) {
    case 'delegate':
      return delegateCommandPrompt(text, mcp, agentCli)
  }
}
