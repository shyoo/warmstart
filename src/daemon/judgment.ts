import type { Consult, RiskGate, Task } from '@shared/tasks.js'
import type { Worker } from '@shared/protocol.js'
import {
  addDependency,
  addMessage,
  admit,
  createTask,
  getTask,
  listTasks,
  messagesFor,
  requireTask,
  runsFor,
  setStatus,
  updateTask
} from './tasks.js'
import { getProject } from './projects.js'
import { knownModelIds, listWorkers, routableModelsFor } from './workers.js'
import { estimateTask, pessimisticOn, type Estimate } from './estimator.js'
import { resolveObjective } from './objective.js'
import { settings } from './settings.js'
import { log } from './log.js'
import { messageBody, oneLine } from './threadline.js'
import { errorMessage } from '@shared/errors.js'

/**
 * The four judgment events: what is asked, what a valid answer looks like, and what happens when
 * there is no answer.
 *
 * ⛔ **Every answer is validated against a closed set before it takes effect.** A worker id has to be
 * one of the candidates offered; a triage action has to be one of four; a model has to be one the
 * cost model knows about; a dependency edge has to point backwards. Anything else is discarded and
 * the deterministic answer is used. The controller is a *source of preference over an answer that
 * already exists*, never a source of instructions.
 *
 * ⚠️ Read the fallbacks first. They are what the fleet actually does most of the time - on a fresh
 * install, on an account out of quota, at three in the morning when the controller's own window has
 * closed - and if a fallback is wrong, the feature is wrong.
 */

/** A decomposition cannot exceed this however much the goal seems to want. Plan §7.2. */
export const MAX_DECOMPOSE_CHILDREN = 8

/**
 * How long a one-line label may be before it stops being one.
 *
 * ⛔ Enforced by rejection, not by truncation. A summary cut off mid-word reads as a bug in the table
 * and is indistinguishable from a title that was genuinely that long; discarding it leaves the
 * honest fallback — the prompt itself — in place.
 */
export const MAX_TITLE_SUMMARY = 80

/**
 * Below this, a title is already the one line the board wants.
 *
 * ⚠️ Above `MAX_TITLE_SUMMARY` on purpose, and by enough to matter. A 90-character title summarised
 * to 80 buys ten characters for a controller turn; the gap is what stops the two constants meeting
 * in the middle and making every slightly-long title worth asking about.
 */
export const TITLE_SUMMARY_THRESHOLD = 120

export interface ApplyResult {
  ok: boolean
  outcome: string
  reason: string
}

const bad = (reason: string): ApplyResult => ({ ok: false, outcome: '', reason })
const good = (outcome: string): ApplyResult => ({ ok: true, outcome, reason: '' })

// ---------------------------------------------------------------------------- the closed sets
//
// ⛔ Pure, and separated from applying on purpose. These are the safety boundary between a language
// model's output and a scheduler that spends money, so they are testable without a database, a
// worker, or a network — and they are tested that way.

export interface DecomposedChild {
  title: string
  acceptance: string
  dependsOn: number[]
  estTokens: number | null
}

export type Validated<T> = { ok: true; value: T } | { ok: false; reason: string }

/**
 * ⛔ The dependency rule is the interesting one: an index must point **backwards**. That is not a
 * stylistic preference — it makes a cycle impossible by construction rather than detectable after the
 * fact, and an agent-authored DAG is exactly where cycles come from (plan §7.2).
 */
export function validateDecomposition(
  answer: Record<string, unknown>,
  maxChildren = MAX_DECOMPOSE_CHILDREN
): Validated<DecomposedChild[]> {
  const raw = answer.children
  if (!Array.isArray(raw) || raw.length === 0) return { ok: false, reason: 'no children in the answer' }
  if (raw.length > maxChildren) {
    return { ok: false, reason: `${raw.length} children exceeds the cap of ${maxChildren}` }
  }

  const children: DecomposedChild[] = []
  for (const [i, entry] of raw.entries()) {
    if (!entry || typeof entry !== 'object') return { ok: false, reason: `child ${i} is not an object` }
    const child = entry as Record<string, unknown>
    const title = typeof child.title === 'string' ? child.title.trim() : ''
    if (!title) return { ok: false, reason: `child ${i} has no title` }

    const deps = child.dependsOn
    const dependsOn: number[] = []
    if (deps !== undefined) {
      if (!Array.isArray(deps)) return { ok: false, reason: `child ${i} has a non-list dependsOn` }
      for (const dep of deps) {
        if (!Number.isInteger(dep) || (dep as number) < 0 || (dep as number) >= i) {
          return { ok: false, reason: `child ${i} depends on ${String(dep)}, which is not an earlier child` }
        }
        dependsOn.push(dep as number)
      }
    }

    children.push({
      title,
      acceptance: typeof child.acceptance === 'string' ? child.acceptance.trim() : '',
      dependsOn,
      estTokens:
        typeof child.estTokens === 'number' && child.estTokens > 0 ? Math.round(child.estTokens) : null
    })
  }
  return { ok: true, value: children }
}

/**
 * The one-line label, if the answer carried a usable one.
 *
 * ⛔ **This never fails a consult.** It rides along on four questions whose real answers decide where
 * work goes; a controller that writes a forty-word "summary" must not thereby throw away a routing
 * decision. So it returns null and the caller carries on — the fallback for no summary is the title,
 * which is always there.
 *
 * ⚠️ Read from `summary`, never from `title`, because `gate` already uses `title` for a rescope and
 * the two mean opposite things: one replaces what the task *is*, the other only labels it.
 */
export function validateTitleSummary(answer: Record<string, unknown>): string | null {
  const raw = typeof answer.summary === 'string' ? answer.summary.trim() : ''
  if (!raw) return null
  // One line. A model that replies with a paragraph has answered a different question, and taking
  // its first line would silently keep half an answer.
  if (raw.includes('\n')) return null
  return raw.length > MAX_TITLE_SUMMARY ? null : raw
}

/**
 * Store a summary if the answer had one, and say nothing at all if it did not.
 *
 * ⚠️ Called for its effect only, from inside the four `apply*` functions and *after* each has
 * validated its own decision. It cannot change what any of them return, and a failure to write a
 * label must never fail the judgment call it rode in on.
 */
function noteTitleSummary(task: Task, answer: Record<string, unknown>): void {
  const summary = validateTitleSummary(answer)
  if (!summary || summary === task.titleSummary) return
  try {
    updateTask(task.id, { titleSummary: summary })
  } catch (err) {
    log.warn('could not store a summarised title:', err)
  }
}

/**
 * The lines that ask for the label, appended to a question that was being asked anyway.
 *
 * ⛔ **Free by construction.** Each of these four questions already carries the full task title —
 * which *is* the prompt, and is the reason the board is unreadable — so the controller has read the
 * thing being summarised before it gets here. The whole cost is one extra output line.
 *
 * ⚠️ Returns nothing for a task whose title is already short. Asking for a one-line summary of one
 * line invites a rewrite of a title the operator chose.
 */
function summaryAsk(task: Task): string[] {
  if (task.title.length <= TITLE_SUMMARY_THRESHOLD) return []
  return [
    '',
    `Also set \`summary\`: one line of at most ${MAX_TITLE_SUMMARY} characters naming what this task`,
    'is, for a board where the full text does not fit. Name the work as it stands — this only ever',
    'changes a label in the UI, never the instruction the agent is given, and the full text is still',
    'shown in the task thread. An over-long or multi-line summary is dropped and the rest of your',
    'answer is used as normal.'
  ]
}

export type TriageAction =
  | { action: 'retry'; why: string }
  | { action: 'human'; why: string }
  | { action: 'rewrite'; prompt: string; why: string }
  | { action: 'escalate'; model: string; why: string }

/**
 * ⛔ `escalate` is checked against the models the **cost model file** knows about. A model agentyard
 * cannot price is one it cannot gate, estimate for, or reason about the context window of — so an
 * invented id is rejected here rather than passed to a CLI to fail at spawn time on somebody's
 * account.
 */
export function validateTriage(
  answer: Record<string, unknown>,
  knownModelIds: string[]
): Validated<TriageAction> {
  const action = typeof answer.action === 'string' ? answer.action.trim() : ''
  const why = typeof answer.why === 'string' ? answer.why.trim() : ''

  if (action === 'retry' || action === 'human') return { ok: true, value: { action, why } }

  if (action === 'rewrite') {
    const prompt = typeof answer.prompt === 'string' ? answer.prompt.trim() : ''
    if (!prompt) return { ok: false, reason: 'rewrite chosen with no replacement prompt' }
    return { ok: true, value: { action, prompt, why } }
  }

  if (action === 'escalate') {
    const model = typeof answer.model === 'string' ? answer.model.trim() : ''
    if (!model) return { ok: false, reason: 'escalate chosen with no model' }
    if (!knownModelIds.includes(model)) {
      return { ok: false, reason: `'${model}' is not a model this cost model can price` }
    }
    return { ok: true, value: { action, model, why } }
  }

  return { ok: false, reason: `'${action}' is not one of retry, rewrite, escalate, human` }
}

export type GateVerdict =
  | { verdict: 'accept' | 'reject' | 'human'; why: string }
  | { verdict: 'rescope'; title: string; why: string }

export function validateGate(answer: Record<string, unknown>): Validated<GateVerdict> {
  const verdict = typeof answer.verdict === 'string' ? answer.verdict.trim() : ''
  const why = typeof answer.why === 'string' ? answer.why.trim() : ''

  if (verdict === 'accept' || verdict === 'reject' || verdict === 'human') {
    return { ok: true, value: { verdict, why } }
  }
  if (verdict === 'rescope') {
    const title = typeof answer.title === 'string' ? answer.title.trim() : ''
    if (!title) return { ok: false, reason: 'rescope chosen with no replacement title' }
    return { ok: true, value: { verdict, title, why } }
  }
  return { ok: false, reason: `'${verdict}' is not one of accept, rescope, reject, human` }
}

export type RouteCandidateTarget =
  | string
  | { workerId: string; model?: string | null; score?: number }
  | RouteCandidate

/**
 * ⛔ Checked against the candidates that were offered.
 * Supports `{ workerId, model }` pairs or legacy bare worker IDs.
 * When bare `workerId` is given without model, falls back to that worker's highest-scoring pair.
 */
export function validateRoute(
  answer: Record<string, unknown>,
  candidateTargets: RouteCandidateTarget[]
): Validated<{ workerId: string; model: string | null; why: string }> {
  const workerId = typeof answer.workerId === 'string' ? answer.workerId.trim() : ''
  if (!workerId) return { ok: false, reason: 'no workerId in the answer' }

  const normalized: Array<{ workerId: string; model: string | null; score: number }> =
    candidateTargets.map((c) => {
      if (typeof c === 'string') {
        return { workerId: c, model: null, score: 0 }
      }
      if ('worker' in c) {
        return {
          workerId: c.worker.id,
          model: c.model ?? null,
          score: c.score ?? 0
        }
      }
      return {
        workerId: c.workerId,
        model: c.model ?? null,
        score: c.score ?? 0
      }
    })

  const matching = normalized.filter((c) => c.workerId === workerId)
  if (matching.length === 0) {
    return { ok: false, reason: `'${workerId.slice(0, 12)}' was not one of the candidates` }
  }

  const why = typeof answer.why === 'string' ? answer.why.trim() : ''
  const hasModel = typeof answer.model === 'string' && answer.model.trim().length > 0
  const model = hasModel ? (answer.model as string).trim() : null

  if (hasModel) {
    const exact = matching.find((c) => c.model === model)
    if (!exact) {
      return { ok: false, reason: `'${workerId.slice(0, 12)}' with model '${model}' was not one of the candidate pairs` }
    }
    return { ok: true, value: { workerId, model: exact.model, why } }
  }

  // Fall back to worker's highest-scoring pair
  const sorted = [...matching].sort((a, b) => b.score - a.score)
  const best = sorted[0]!
  return { ok: true, value: { workerId, model: best.model, why } }
}

// ---------------------------------------------------------------------------- is it still worth asking

/**
 * A question nobody is asking any more.
 *
 * Between enqueue and drain, a person may have cancelled the task, deleted it, or dealt with it. The
 * cheapest consult is the one that is never run.
 */
export function questionStillStands(consult: Consult): { ok: boolean; reason: string } {
  if (!consult.subjectId) return { ok: true, reason: '' }
  const task = getTask(consult.subjectId)
  if (!task) return { ok: false, reason: 'the task is gone' }
  if (task.deletedAt) return { ok: false, reason: 'the task was deleted' }

  if (consult.kind === 'decompose') {
    return task.status === 'assigned' || task.status === 'ready'
      ? { ok: true, reason: '' }
      : { ok: false, reason: `the plan task is ${task.status}` }
  }
  if (consult.kind === 'route') {
    return task.status === 'ready'
      ? { ok: true, reason: '' }
      : { ok: false, reason: `the task is ${task.status}` }
  }
  if (consult.kind === 'gate') {
    return task.status === 'paused_user'
      ? { ok: true, reason: '' }
      : { ok: false, reason: `the task is already ${task.status}` }
  }
  if (consult.kind === 'title') {
    // ⛔ A label is asked about a task that is very likely still running — that is the whole
    // point of it. Falling through to triage's `awaiting_human`/`failed` gate dropped almost
    // every title consult as "overtaken" before it was ever answered.
    return ['completed', 'cancelled', 'failed'].includes(task.status)
      ? { ok: false, reason: `the task is already ${task.status}` }
      : { ok: true, reason: '' }
  }
  // triage
  return task.status === 'awaiting_human' || task.status === 'failed'
    ? { ok: true, reason: '' }
    : { ok: false, reason: `the task moved on to ${task.status}` }
}

// ---------------------------------------------------------------------------- 1. decompose

/**
 * ⛔ **Titles and acceptance criteria, never prompts.**
 *
 * A milestone plan is a roadmap, not a task DAG (plan §18.1). The evidence is this repository: an M2
 * ticket written the day the plan was drafted would have said *"host sessions in a PTY"*, which M1
 * then measured to be impossible; an M3 ticket would have said *"poll `claude -p /usage`"*, which
 * spends a real turn per poll. Five of six prompts would have been rewritten - and a stale prompt is
 * worse than no prompt, because somebody follows it.
 *
 * So decomposition writes the *shape* of the work, the children land as `paused_user`, and the prompt is
 * written when resumed, when what the previous milestone learned is known.
 */
export function decomposeQuestion(task: Task): string {
  const maxChildren = task.constraints?.pieceLimit ?? MAX_DECOMPOSE_CHILDREN
  const project = task.projectId ? getProject(task.projectId) : null
  const goal = [task.title, ...messagesFor(task.id).filter((m) => m.role === 'human').map((m) => m.text)]
  const open = listTasks({ ...(task.projectId ? { projectId: task.projectId } : {}) })
    .filter((t) => t.id !== task.id && !['completed', 'cancelled', 'failed'].includes(t.status))
    .slice(0, 40)
    .map((t) => `- t${t.seq} (${t.status}): ${t.title}`)

  return [
    'You are the planning controller for Warmstart, a scheduler that routes coding-agent work.',
    'Break the goal below into a small number of sequenced pieces of work.',
    '',
    '# Goal',
    goal.join('\n\n'),
    '',
    project ? `# Project\n${project.name} (${project.root})` : '# Project\nnone',
    '',
    open.length ? `# Work already on the board — do not duplicate any of it\n${open.join('\n')}` : '',
    '',
    '# How to answer',
    'Reply with a single JSON object and nothing else that matters:',
    '',
    '```json',
    '{"children":[{"title":"...","acceptance":"...","dependsOn":[0],"estTokens":250000}],' +
      '"note":"...","summary":"..."}',
    '```',
    '',
    'Rules, all of which are enforced — an answer that breaks one is discarded entirely:',
    `- At most ${maxChildren} children. Prefer whole pieces of work; split only where the`,
    '  work is genuinely wide. Four large children beat twelve small ones.',
    '- List them in dependency order. Every index in `dependsOn` must be SMALLER than the child\'s own',
    '  position in the array. Cycles are impossible if you follow this, and rejected if you do not.',
    '- `title` is one line, as you would say it to a colleague. `acceptance` is how someone would know',
    '  it is done.',
    '- `estTokens` is a rough total token cost, or omit it.',
    '',
    '⛔ Do NOT write prompts, instructions, or implementation notes for these children.',
    'They are created paused and the prompt for each is written later, when it is resumed,',
    'from what the preceding work actually learned. A prompt written now would be a guess, and a stale',
    'prompt is worse than no prompt because somebody follows it.',
    ...summaryAsk(task)
  ]
    .filter((line) => line !== '')
    .join('\n')
}

function applyDecompose(task: Task, answer: Record<string, unknown>): ApplyResult {
  // ⛔ The whole answer is validated before anything is created. A half-applied decomposition leaves
  // a task list that is neither the old plan nor the new one, which is worse than either.
  const maxChildren = task.constraints?.pieceLimit ?? MAX_DECOMPOSE_CHILDREN
  const checked = validateDecomposition(answer, maxChildren)
  if (!checked.ok) return bad(checked.reason)
  noteTitleSummary(task, answer)

  const created: Task[] = []
  for (const child of checked.value) {
    const made = createTask({
      title: child.title,
      projectId: task.projectId,
      parentTaskId: task.id,
      createdBy: { kind: 'controller' },
      priority: task.constraints?.piecePriority ?? task.priority,
      finishPolicy: task.constraints?.pieceFinishPolicy ?? 'commit-and-merge',
      sessionSharing: task.constraints?.pieceSessionSharing ?? 'on',
      constraints: task.constraints?.pieceConstraints ?? {},
      // ⛔ Paused. The most open-ended thing the controller produces lands held so it
      // cannot dispatch, is not assigned and holds no worker until a person reviews it.
      status: 'paused_user',
      ...(child.estTokens ? { estTokens: child.estTokens } : {})
    })
    if (child.acceptance) {
      addMessage(made.id, 'system', `Done when: ${oneLine(child.acceptance)}`, null, [], {
        ...(oneLine(child.acceptance) === child.acceptance ? {} : { detail: child.acceptance })
      })
    }
    created.push(made)
    for (const dep of child.dependsOn) {
      const target = created[dep]
      if (target) addDependency(made.id, target.id)
    }
  }

  const note = typeof answer.note === 'string' ? answer.note.trim() : ''
  const named = created.map((c) => `t${c.seq}`).join(', ')
  addMessage(task.id, 'system', `Decomposed into ${created.length} paused task(s): ${named}`, null, [], {
    detail: [
      'Each starts paused on purpose - its prompt is written when you resume it, not now.',
      ...(note ? ['', note] : [])
    ].join('\n')
  })
  setStatus(task.id, 'completed')
  return good(`${created.length} paused tasks: ${named}`)
}

// ---------------------------------------------------------------------------- 2. triage

export function triageQuestion(task: Task): string {
  const attempts = runsFor(task.id)
    .slice(0, 5)
    .map(
      (r) =>
        `- ${new Date(r.startedAt).toISOString()} on run ${r.id.slice(0, 8)}: ${r.outcome ?? 'open'}` +
        `${r.note ? ` — ${r.note}` : ''}`
    )
  const thread = messagesFor(task.id)
    .slice(-12)
    .map((m) => `${m.role}: ${messageBody(m).slice(0, 600)}`)
  const models = knownModels(task)

  return [
    'You are the controller for Warmstart. A task has failed more than once and is parked for a',
    'person. Decide whether it is worth another attempt, and if so, what should change.',
    '',
    `# Task t${task.seq}`,
    task.title,
    '',
    `# Attempts\n${attempts.join('\n') || 'none recorded'}`,
    '',
    `# Thread\n${thread.join('\n') || 'empty'}`,
    '',
    '# How to answer',
    'Reply with a single JSON object:',
    '',
    '```json',
    '{"action":"retry"|"rewrite"|"escalate"|"human","prompt":"...","model":"...","why":"...",' +
      '"summary":"..."}',
    '```',
    '',
    '- `retry` — nothing was wrong with the instruction; the failure looks transient.',
    '- `rewrite` — the instruction was the problem. Supply `prompt`: the replacement, written from',
    '  what the attempts show. This is the one that usually pays.',
    '- `escalate` — the work needs a more capable model. Supply `model`, one of:',
    `  ${models.length ? models.join(', ') : '(none known — do not choose this)'}`,
    '- `human` — a person has to decide something. Choose this freely; it is the safe answer and it',
    '  is what happens anyway if you do not reply.',
    '',
    '`why` is one line, for the person reading the task later.',
    ...summaryAsk(task)
  ].join('\n')
}

/**
 * The models this task could legitimately be escalated to.
 *
 * ⛔ Read from the cost model file, not from a list in code. A model agentyard cannot price is one it
 * cannot gate, estimate for, or reason about the context window of - so an id outside this set is
 * rejected rather than passed through to a CLI to fail at spawn time on somebody's account.
 */
function knownModels(task: Task): string[] {
  const adapterId = task.constraints.adapterId ?? 'claude-code'
  try {
    return knownModelIds(adapterId)
  } catch (err) {
    log.warn('could not read the model list for a triage question:', err)
    return []
  }
}

function applyTriage(task: Task, answer: Record<string, unknown>): ApplyResult {
  const checked = validateTriage(answer, knownModels(task))
  if (!checked.ok) return bad(checked.reason)
  noteTitleSummary(task, answer)
  const decision = checked.value
  const why = decision.why ? ` ${decision.why}` : ''

  switch (decision.action) {
    case 'human':
      addMessage(task.id, 'system', 'Controller needs you', null, [], { detail: `This needs a person.${why}` })
      setStatus(task.id, 'awaiting_human', {
        assignee: 'human',
        holdReason: `the controller decided this needs a person.${why}`
      })
      return good('handed to a person')

    case 'retry':
      addMessage(task.id, 'system', 'Controller: retrying unchanged', null, [], { detail: why.trim() })
      setStatus(task.id, 'ready')
      return good('queued for another attempt')

    case 'rewrite':
      // The replacement is filed as a controller-role message so the next run's prompt carries it. The
      // system note above it records where it came from, so nobody later reads it as something the
      // operator typed.
      addMessage(task.id, 'system', 'Controller rewrote the instruction', null, [], { detail: why.trim() })
      addMessage(task.id, 'controller', decision.prompt)
      setStatus(task.id, 'ready')
      return good('instruction rewritten and requeued')

    case 'escalate':
      updateTask(task.id, { constraints: { ...task.constraints, model: decision.model } })
      addMessage(task.id, 'system', `Controller escalated to ${decision.model}`, null, [], { detail: why.trim() })
      setStatus(task.id, 'ready')
      return good(`escalated to ${decision.model}`)
  }
}

// ---------------------------------------------------------------------------- 3. gate

/**
 * Should this agent-filed task be admitted, reviewed, or handed to a person?
 *
 * ⛔ Rule-based and cheap, because it runs on **every** agent-filed task and the point of the gate is
 * to contain task explosion, not to add a turn to it. Only what this returns as `controller` costs
 * anything. Plan §7.2.
 */
/**
 * A cost, said the way the operator evaluates one: money first, tokens beside it.
 *
 * ⛔ Never `$0.00` for an unpriced estimate. Where there is no dollar figure the sentence is the
 * token sentence this file has always produced — a controller reading "$0.00" would conclude the
 * work was free, which is the opposite of "nobody could measure it".
 */
function costPhrase(estimate: Estimate): string {
  return estimate.usd === null
    ? `${estimate.tokens} tokens`
    : `$${estimate.usd.toFixed(2)} (${estimate.tokens} tokens)`
}

export function riskOf(task: Task): { gate: RiskGate; why: string } {
  const project = task.projectId ? getProject(task.projectId) : null
  const objective = resolveObjective(project?.config?.objective, task.objective, settings().objective)
  const cost = objective.cost
  // A cost-weighted operator gates one generation sooner: the cheapest agent-authored task is the
  // one that was never admitted.
  const gateAboveDepth = cost > 0.5 ? 1 : 2

  if (task.lineageDepth > 2) {
    return { gate: 'human', why: `three agent generations from anything a person asked for` }
  }
  const parent = task.parentTaskId ? getTask(task.parentTaskId) : null
  // ⛔ Cross-project filings skip the controller gate and auto-admit as `ready`: the controller
  // lacks the originating project's conversation context and has rejected legitimate
  // user-requested cross-project work as "scope creep" (t1466). Authority stays narrowed by
  // `mandate.projectIds`, `spawn_tasks`, no inherited folder grants, no inherited `landingTarget`,
  // and `aggregate` refusal.
  if (parent && parent.projectId !== task.projectId) {
    const fromName = parent.projectId ? (getProject(parent.projectId)?.name ?? 'another project') : 'no project'
    const toName = project?.name ?? 'no project'
    return {
      gate: 'auto',
      why: `targets another project (${toName}, filed from t${parent.seq} in ${fromName})`
    }
  }
  const remaining = parent ? Math.max(0, parent.budget.grantedTokens - parent.budget.spentTokens) : 0
  // ⛔ Estimated against the most expensive agent the fleet has measured, not the fleet's middle.
  // Nothing has chosen a worker at this point, and the two answers differ by 81x on this install's
  // data (estimator.ts) — a gate fed the middle number admits Antigravity work against a budget it
  // cannot fit in.
  // ⚠️ The comparison stays in tokens, because a budget is granted and spent in tokens. Money is
  // reported beside it where it is known — it is what an operator on a subscription actually reads —
  // but a dollar figure is `n/a` often enough that gating on it would gate on nothing.
  const estimated = estimateTask(task, pessimisticOn())
  const estimate = estimated.tokens

  if (parent && parent.budget.grantedTokens > 0 && estimate > remaining) {
    return {
      gate: 'controller',
      why:
        `estimated ${costPhrase(estimated)} against ${remaining} left in its parent's budget`
    }
  }
  if (parent?.kind === 'conversation') {
    return {
      gate: 'auto',
      why: `filed during interactive conversation t${parent.seq}`
    }
  }
  if (task.mandate.allowed.includes('push') && task.lineageDepth > gateAboveDepth) {
    return { gate: 'controller', why: 'can push, and is more than one generation from a person' }
  }
  if (task.mandate.allowed.includes('commit') || task.mandate.allowed.includes('push')) {
    return { gate: 'controller', why: 'writes to a repository' }
  }
  return { gate: 'auto', why: 'read-only or small, within its parent’s budget' }
}

export function gateQuestion(task: Task, why: string): string {
  const parent = task.parentTaskId ? getTask(task.parentTaskId) : null
  const parentProject = parent?.projectId ? getProject(parent.projectId) : null
  const targetProject = task.projectId ? getProject(task.projectId) : null
  const crossProjectNote =
    parent && parent.projectId !== task.projectId
      ? ` — targeting project "${targetProject?.name ?? 'none'}" from "${parentProject?.name ?? 'none'}"`
      : ''
  const siblings = listTasks({ ...(task.projectId ? { projectId: task.projectId } : {}) })
    .filter((t) => t.id !== task.id && !['completed', 'cancelled', 'failed'].includes(t.status))
    .slice(0, 30)
    .map((t) => `- t${t.seq} (${t.status}): ${t.title}`)

  const fromConversation = parent?.kind === 'conversation'
  return [
    fromConversation
      ? 'You are the controller for Warmstart. A follow-up task was filed from an interactive conversation with the operator.'
      : 'You are the controller for Warmstart. An agent filed this task while working on something else.',
    fromConversation
      ? 'Decide whether it should be admitted or handed to the operator rather than rejecting user-directed follow-ups lightly.'
      : 'Decide whether it should exist, and in what form. Cheap to reject; expensive to let a fleet',
    ...(fromConversation ? [] : ['generate its own work unchecked.']),
    '',
    `# Filed task t${task.seq}`,
    task.title,
    messagesFor(task.id)
      .filter((m) => m.role !== 'system')
      .slice(0, 4)
      .map((m) => m.text.slice(0, 800))
      .join('\n'),
    '',
    `# Why it reached you\n${why}`,
    `# Provenance\nlineage depth ${task.lineageDepth}, ` +
      (parent
        ? `${fromConversation ? 'filed during interactive conversation' : 'filed by an agent working on'} t${parent.seq} "${parent.title}"`
        : 'filed by an agent working on an unknown task') +
      crossProjectNote,
    `# Authority it would run under\n${task.mandate.allowed.join(', ')}`,
    `# Estimated cost\n${costPhrase(estimateTask(task, pessimisticOn()))} ` +
      `(${estimateTask(task, pessimisticOn()).basis})`,
    '',
    siblings.length ? `# Other open work in this project\n${siblings.join('\n')}` : '',
    '',
    '# How to answer',
    '```json',
    '{"verdict":"accept"|"rescope"|"reject"|"human","title":"...","why":"...","summary":"..."}',
    '```',
    '',
    '- `accept` — worth doing as filed. It joins the queue.',
    '- `rescope` — worth doing, but not like this. Supply a narrower `title`.',
    '- `reject` — duplicate, out of scope, or not worth the tokens. The task is cancelled, not',
    '  deleted: it stays on the board with your reason on it.',
    '- `human` — the call is not yours to make.',
    '',
    '`why` is one line and will be shown on the task.',
    // ⚠️ `title` and `summary` are not the same field, and this is the one question where both are
    // offered: `title` *replaces* what the task is on a rescope, `summary` only labels it.
    ...summaryAsk(task)
  ]
    .filter((line) => line !== '')
    .join('\n')
}

function applyGate(task: Task, answer: Record<string, unknown>): ApplyResult {
  const checked = validateGate(answer)
  if (!checked.ok) return bad(checked.reason)
  const decision = checked.value
  const why = decision.why ? ` ${decision.why}` : ''

  switch (decision.verdict) {
    case 'accept':
      noteTitleSummary(task, answer)
      addMessage(task.id, 'system', 'Controller admitted this', null, [], { detail: why.trim() })
      setStatus(task.id, 'ready')
      admit(task.id)
      return good(`t${task.seq} admitted`)

    case 'rescope':
      // ⛔ Both in one write, because `updateTask` drops a summary whenever the title changes under
      // it — rightly, since a label for text nobody asked for any more is worse than none. Here the
      // controller has just read the new title and written the label for it, so they go together or
      // the label is lost the moment it is stored.
      updateTask(task.id, {
        title: decision.title,
        titleSummary: validateTitleSummary(answer)
      })
      addMessage(task.id, 'system', 'Controller rescoped this', null, [], { detail: why.trim() })
      setStatus(task.id, 'ready')
      admit(task.id)
      return good(`t${task.seq} rescoped and admitted`)

    case 'reject':
      // ⚠️ Labelled even though it is being cancelled: a rejected task stays on the board as evidence
      // (below), and evidence nobody can read at a glance is evidence nobody reads.
      noteTitleSummary(task, answer)
      // ⛔ Cancelled, never deleted. Plan §7.4 - an agent's rejected idea is evidence about how the
      // fleet behaves, and the only tier that can delete anything is a person.
      addMessage(task.id, 'system', 'Controller rejected this', null, [], { detail: why.trim() })
      setStatus(task.id, 'cancelled')
      return good(`t${task.seq} rejected`)

    case 'human':
      noteTitleSummary(task, answer)
      addMessage(task.id, 'system', 'Controller passed this to you', null, [], { detail: why.trim() })
      setStatus(task.id, 'awaiting_human', {
        assignee: 'human',
        holdReason: `the controller passed this to you.${why}`
      })
      return good(`t${task.seq} handed to a person`)
  }
}

// ---------------------------------------------------------------------------- 4. route

/**
 * What the candidate would be starting from.
 *
 * ⛔ `reopen` is not a level of cold. The scorer treats a closed-but-reopenable conversation as
 * holding the task — `affinity 1 · cold 0`, see `reopenableFor` — and the dispatch really does
 * reopen it, so a question that called it a "cold start" was describing a candidate the arithmetic
 * beside it had already priced as warm.
 */
export type RouteReuse = 'live' | 'reopen' | null

export interface RouteCandidate {
  worker: Worker
  model?: string | null
  score: number
  /** Whether a conversation already holds this task on this account — live, or reopenable. */
  warm: boolean
  /** Which kind of reuse `warm` is, where the caller knows. Absent reads as plain warm/cold. */
  reuse?: RouteReuse
  /**
   * What *this* candidate would cost, priced with its own agent, model and start.
   *
   * ⛔ The question used to carry one figure for the whole task — `pessimisticOn()`, the worst agent
   * the fleet has measured, always the same number for every candidate — so nothing the controller
   * was shown could tell it that one candidate already held the context the other would pay to
   * rebuild. This is the estimate that priced the candidate's own `price` term.
   */
  estimate?: Estimate | null
  note: string
  /**
   * One line: what the arithmetic actually weighed for this candidate, and what it could not
   * measure at all.
   *
   * ⛔ **Two equal numbers and no way to tell them apart is not a tie, it is a missing input.**
   * Measured on t39–t42 (2026-08-30): four consecutive consults offered `-0.120` against `-0.120`,
   * and each answer reasoned from the *labels* — "Claude is the assistant running this controller",
   * "the candidate named Antigravity" — because the numbers said nothing. This line is what fixes
   * that, and one line is enough to: it names the live terms with their contributions and the dead
   * ones by name.
   *
   * ⚠️ The full derivation — every weight, value and basis — is *not* here. It is generated all the
   * same and stored on the consult's `detail` for the judgment-call UI, because it is evidence for a
   * person debugging a decision, not input the controller needs to pick an id, and it cost roughly a
   * hundred lines a consult to send.
   */
  considered?: string
  /** The full term-by-term derivation, for `routeDetail` and the UI. Never sent to the controller. */
  formula?: string[]
}

/**
 * What this candidate would be starting from, in the words a controller has to reason with.
 *
 * ⛔ Reads `reuse` where the caller supplied it and falls back to `warm`, so the phrase can never
 * contradict the `affinity` and `cold` terms printed under it. A reopenable conversation described
 * as a "cold start" is the exact mismatch this exists to prevent.
 */
function reusePhrase(c: RouteCandidate): string {
  if (c.reuse === 'live') return 'already holds this task’s context in a live conversation'
  if (c.reuse === 'reopen') {
    return 'holds this task’s own conversation, closed but reopenable — reusing it skips rebuilding the context'
  }
  return c.warm ? 'already holds this task’s context' : 'cold start'
}

/**
 * The one line that names a candidate, shared by the question and the detail so a person auditing a
 * decision reads the same sentence the controller was given.
 */
function candidateLine(c: RouteCandidate): string {
  const cost = c.estimate ? `, ~${costPhrase(c.estimate)} from there` : ''
  return (
    `- ${c.worker.id}${c.model ? ` (${c.model})` : ''} — ${c.worker.label}: score ${c.score.toFixed(3)}, ` +
    `${reusePhrase(c)}${cost}${c.note ? `, ${c.note}` : ''}`
  )
}

/**
 * ⚠️ **The weakest of the four, and gated hardest.**
 *
 * A tie means the alternatives are by definition close, so the most this can win back is ε — while
 * costing a real turn. It fires only on a task expensive enough that ε is worth more than the turn,
 * and only when the deterministic scorer genuinely cannot separate two candidates. Everywhere else,
 * the arithmetic decides and nothing is spent.
 *
 * ⛔ **Totals and one line of reasoning per candidate, and nothing else.** The score legend and the
 * per-candidate term tables used to be pasted in here; they are debugging evidence for a person and
 * the controller does not need them to choose between two ids, so they now live on the consult's
 * `detail` — see `routeDetail`.
 */
export function routeQuestion(task: Task, candidates: RouteCandidate[]): string {
  const priced = candidates.some((c) => c.estimate)
  return [
    'You are the controller for Warmstart. Two accounts score within a hair of each other for a large',
    'task, so the arithmetic cannot separate them. Pick one.',
    '',
    `# Task t${task.seq}`,
    task.title,
    // ⛔ Only where no candidate could be priced on its own. This figure is `pessimisticOn()` — the
    // worst agent the fleet has measured, identical for every candidate — and printing it above a
    // list that prices each candidate separately invites the two to be read as the same quantity.
    ...(priced
      ? []
      : [
          `estimated ${costPhrase(estimateTask(task, pessimisticOn()))} ` +
            `(${estimateTask(task, pessimisticOn()).basis})`
        ]),
    '',
    '# Candidates',
    // ⚠️ Scores are on one linear, unitless scale and HIGHER WINS. Said once, in a line, because a
    // bare `-0.120` is unfalsifiable without it — a reader cannot tell which end is better.
    'Scores are on one linear scale and HIGHER WINS; these are within ε of each other, which is why',
    'you are being asked. Each candidate lists what the arithmetic weighed for it, and — where it',
    'could be priced — what that candidate in particular would cost from where it starts.',
    ...candidates.flatMap((c) => [
      '',
      candidateLine(c),
      ...(c.considered ? [`  weighed: ${c.considered}`] : [])
    ]),
    '',
    // ⭐ The one preference to state outright, because it is the cheapest move on the board and the
    // arithmetic has just failed to express it: a conversation that already holds this task is a
    // prompt cache and a memory of the work that both already exist, and every other candidate pays
    // for both again from nothing.
    'If nothing else separates them, pick the candidate that already holds this task’s conversation —',
    'live or reopenable. Reusing it skips a full cold start; the alternative rebuilds the same context',
    'from scratch. Only pass it over for a reason you can name from what is listed above.',
    '',
    '# How to answer',
    '```json',
    '{"workerId":"<one of the ids above, verbatim>","model":"<model if specified>","why":"...","summary":"..."}',
    '```',
    '',
    'Any id not in that list is discarded and the highest-scoring candidate is used instead.',
    '',
    '⚠️ A term listed as unmeasurable is not a small effect — on this fleet it is usually one that',
    'could not be read at all. Reason from what the candidates actually show, and say plainly when',
    'nothing separates them rather than inventing a reason from their names.',
    ...summaryAsk(task)
  ].join('\n')
}

/**
 * The same arithmetic, in full, for a person — never for the controller.
 *
 * ⛔ **Written to `consult.detail`, which nothing in the ask path reads.** This is the legend and the
 * term-by-term table that `routeQuestion` used to carry: it exists so a routing decision can be
 * *checked* afterwards in the judgment-call UI rather than believed, and so the derivation shown to
 * a person is the same arithmetic that ordered the candidates.
 */
export function routeDetail(
  task: Task,
  candidates: RouteCandidate[],
  legend: string[] = []
): string {
  return [
    `Routing t${task.seq}: how each score was built.`,
    'Not sent to the controller — it is shown the totals and one line per candidate.',
    ...(legend.length ? ['', '# How a score is built', ...legend] : []),
    '',
    '# Candidates',
    ...candidates.flatMap((c) => [
      '',
      candidateLine(c),
      // ⚠️ Indented under its own candidate rather than gathered into one table: a reader comparing
      // two candidates is comparing two of these blocks line for line.
      ...(c.formula ?? [])
    ])
  ].join('\n')
}

function applyRoute(task: Task, answer: Record<string, unknown>): ApplyResult {
  // Checked twice, against two different sets, because they answer two different questions. Here:
  // is this a worker at all? In the scheduler, when the answer is read: is it still a *candidate* -
  // an account can be disabled, fill its window, or lose its sign-in between this and the next tick.
  const allCandidates: RouteCandidateTarget[] = listWorkers().flatMap((w) => {
    const models = routableModelsFor(w)
    return models.map((m) => ({ workerId: w.id, model: m }))
  })
  const checked = validateRoute(answer, allCandidates.length ? allCandidates : listWorkers().map((w) => w.id))
  if (!checked.ok) return bad(checked.reason)
  noteTitleSummary(task, answer)
  const { workerId, model } = checked.value
  const label = listWorkers().find((w) => w.id === workerId)?.label ?? workerId.slice(0, 8)
  const modelText = model ? ` (${model})` : ''
  return good(`t${task.seq} routed to ${label}${modelText}`)
}

// ---------------------------------------------------------------------------- 5. title

/**
 * What is this task, in one line?
 *
 * ⚠️ **The one kind that decides nothing.** Every other consult moves work, spends a budget or picks
 * an account; this writes `titleSummary`, which only the UI reads. It exists because `title` *is* the
 * prompt — the task form files an entire textarea into it — so a board of operator-written tasks is a
 * board of paragraphs, while the four questions that could summarise for free fire on a minority of
 * tasks: `route` only on a near-tie for an expensive task, `gate` only on agent-filed work.
 *
 * ⛔ **Opt-in, off by default** (`summariseTitles`). It is the only consult that costs a turn without
 * changing what runs, so an operator who would rather not spend turns on labels pays nothing and
 * loses nothing — the board goes on showing prompts, which is what it does today.
 *
 * ⛔ Deliberately the cheapest question in the file: the title, and nothing else. No thread, no
 * siblings, no attempts, no cost model — none of which help name a paragraph, and all of which would
 * turn the cheap kind into an expensive one.
 */
export function titleQuestion(task: Task): string {
  return [
    'Name this task in one line, for a board where the full text does not fit.',
    '',
    `# Task t${task.seq}`,
    task.title,
    '',
    '# How to answer',
    'Reply with a single JSON object and nothing else that matters:',
    '',
    '```json',
    '{"summary":"..."}',
    '```',
    '',
    `- At most ${MAX_TITLE_SUMMARY} characters, on one line, as you would say it to a colleague.`,
    '- Name the work; do not restate the instructions. "Fix the quota reset horizon in routing", not',
    '  "The user wants the assistant to look at the routing code and consider whether ...".',
    '',
    '⛔ This changes a label and nothing else. The text above stays exactly as it is and is still what',
    'the agent is given, so nothing you write here can alter, narrow or improve the work itself.'
  ].join('\n')
}

function applyTitle(task: Task, answer: Record<string, unknown>): ApplyResult {
  const summary = validateTitleSummary(answer)
  // ⛔ Failing is right here, and only here. On the other four kinds a bad summary is discarded and
  // the real decision still lands; this consult has no other content, so an unusable answer is no
  // answer — and saying so puts the fallback on the record instead of a silent success.
  if (!summary) return bad(`no usable one-line summary (at most ${MAX_TITLE_SUMMARY} characters)`)
  updateTask(task.id, { titleSummary: summary })
  return good(`t${task.seq} labelled “${summary}”`)
}

// ---------------------------------------------------------------------------- apply and fall back

export function applyConsult(consult: Consult, answer: Record<string, unknown>): ApplyResult {
  const task = consult.subjectId ? getTask(consult.subjectId) : null
  if (!task) return bad('the task this was about is gone')
  try {
    switch (consult.kind) {
      case 'decompose':
        return applyDecompose(task, answer)
      case 'triage':
        return applyTriage(task, answer)
      case 'gate':
        return applyGate(task, answer)
      case 'route':
        return applyRoute(task, answer)
      case 'title':
        return applyTitle(task, answer)
    }
  } catch (err) {
    return bad(`applying the answer failed: ${errorMessage(err)}`)
  }
}

/**
 * What happens when there is no answer — and what happens most of the time.
 *
 * ⛔ Every one of these is *safe*, not merely defined. Nothing here dispatches work, spends a budget,
 * or invents a plan: the fallback for a question about judgment is to stop and ask a person, except
 * where a perfectly good deterministic answer already exists (route), or where the safe state is
 * simply to leave the work where it is (gate).
 */
export function fallbackFor(consult: Consult): string {
  const task = consult.subjectId ? getTask(consult.subjectId) : null
  if (!task) return 'nothing to do; the task is gone'

  try {
    switch (consult.kind) {
      case 'decompose':
        // ⛔ Never guess a decomposition. A made-up plan looks exactly like a real one on a board.
        addMessage(task.id, 'system', 'Needs decomposing — no controller was available', null, [], {
          detail:
            'This needs decomposing and no controller was available to do it. Break it into tasks by ' +
            'hand, or designate a controller account and requeue it.'
        })
        setStatus(task.id, 'awaiting_human', {
          assignee: 'human',
          holdReason: 'this needs breaking into tasks and no controller was available to do it'
        })
        return 'left for a person to decompose'

      case 'triage':
        // Already where the deterministic path put it. Saying so is the point: silence would read as
        // a controller decision.
        addMessage(task.id, 'system', 'Failed more than once — no controller was available', null, [], {
          detail: 'This has failed more than once and no controller was available to diagnose it.'
        })
        setStatus(task.id, 'awaiting_human', {
          assignee: 'human',
          holdReason: 'this has failed more than once and no controller was available to diagnose it'
        })
        return 'left for a person to triage'

      case 'gate':
        addMessage(task.id, 'system', 'Held for your review — no controller was available', null, [], {
          detail:
            'Filed by an agent and held for review; no controller was available. It stays waiting on you until ' +
            'you resume or delete it.'
        })
        setStatus(task.id, 'awaiting_human', {
          assignee: 'human',
          holdReason: 'filed by an agent and held for review — no controller was available'
        })
        return 'left for a person to review'

      case 'route':
        // The arithmetic already had an answer; that is the whole reason this consult is optional.
        return 'the highest-scoring worker is used'

      case 'title':
        // ⛔ Nothing is said on the task and nothing is changed. An unlabelled task is not in a worse
        // state than it was before it was asked about — the board goes on showing its prompt, which
        // is the true thing to show. A system message here would be noise on every long task, about
        // a question the operator never sees the point of having asked.
        return 'the task keeps showing its prompt'
    }
  } catch (err) {
    log.warn('a consult fallback failed:', err)
    return 'the fallback could not be applied'
  }
}

/** Build the question for a queued consult. Kept here so every kind's wording lives in one file. */
export function questionFor(kind: Consult['kind'], taskId: string, extra?: string): string {
  const task = requireTask(taskId)
  switch (kind) {
    case 'decompose':
      return decomposeQuestion(task)
    case 'triage':
      return triageQuestion(task)
    case 'gate':
      return gateQuestion(task, extra ?? 'project policy')
    case 'route':
      return extra ?? routeQuestion(task, [])
    case 'title':
      return titleQuestion(task)
  }
}
