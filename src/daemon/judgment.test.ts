import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Consult } from '@shared/tasks.js'
import { closeDb, db, openDb } from './db.js'
import {
  applyConsult,
  fallbackFor,
  gateQuestion,
  MAX_TITLE_SUMMARY,
  questionStillStands,
  riskOf,
  TITLE_SUMMARY_THRESHOLD,
  titleQuestion,
  validateRoute,
  validateTitleSummary
} from './judgment.js'
import { addProject } from './projects.js'
import { admitAgentTask } from './api/support.js'
import { createTask, getTask, listTasks, messagesFor, setStatus, updateTask } from './tasks.js'

/**
 * What actually happens to the board when the controller answers — and when it does not.
 *
 * ⛔ Against a real database, because this is where the two claims M4 rests on either hold or do not:
 * a decomposition lands in the one status that cannot dispatch, and *every* fallback leaves the fleet
 * somewhere safe and visible. Both are properties of the rows that come out, not of the prompt that
 * went in, so they are checked by reading the rows.
 *
 * ⛔ Spends nothing and starts no process: this exercises applying an answer, never obtaining one.
 */

let dir: string

beforeAll(() => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-judgment-'))
  openDb(join(dir, 'test.db'))
})

afterAll(() => {
  closeDb()
  rmSync(dir, { recursive: true, force: true })
})

function consultFor(kind: Consult['kind'], subjectId: string): Consult {
  return {
    id: `consult-${kind}-${subjectId.slice(0, 8)}`,
    kind,
    subjectId,
    status: 'pending',
    question: '(not used here — this exercises applying an answer, not obtaining one)',
    detail: null,
    workerId: null,
    sessionId: null,
    answer: null,
    outcome: null,
    fallbackReason: null,
    spentTokens: 0,
    createdAt: Date.now(),
    startedAt: null,
    endedAt: null
  }
}

describe('decomposition lands on the board', () => {
  it('creates drafts in dependency order and completes the plan task', () => {
    const plan = createTask({ title: 'Ship the thing end to end', kind: 'plan' })
    const result = applyConsult(consultFor('decompose', plan.id), {
      children: [
        { title: 'Fleet substrate', acceptance: 'a worker can be commissioned' },
        { title: 'Tasks and approvals', dependsOn: [0] },
        { title: 'Cost intelligence', dependsOn: [1], estTokens: 400_000 }
      ],
      note: 'Three, because the middle one is genuinely wide.'
    })

    expect(result.ok, result.reason).toBe(true)
    const children = listTasks().filter((t) => t.parentTaskId === plan.id)
    expect(children).toHaveLength(3)

    // ⛔ The load-bearing one. The most open-ended thing the controller produces lands held so it
    // dispatches nothing, is assigned to nobody and holds no worker.
    expect(children.every((c) => c.status === 'paused_user')).toBe(true)
    expect(children.every((c) => c.assignee === null)).toBe(true)

    const [first, second, third] = children
    expect(first?.dependsOn).toEqual([])
    expect(second?.dependsOn).toEqual([first?.id])
    expect(third?.dependsOn).toEqual([second?.id])
    expect(third?.estTokens).toBe(400_000)

    // The children are authored by the controller, not attributed to the operator.
    expect(children.every((c) => c.createdBy.kind === 'controller')).toBe(true)

    expect(getTask(plan.id)?.status).toBe('completed')
    const said = messagesFor(plan.id)
      .map((m) => m.text)
      .join('\n')
    expect(said).toContain('paused')
    // An acceptance criterion is recorded; a prompt deliberately is not.
    expect(messagesFor(first?.id ?? '').map((m) => m.text)).toContain(
      'Done when: a worker can be commissioned'
    )
  })

  it('creates nothing at all when one child is invalid', () => {
    const plan = createTask({ title: 'A plan with a bad edge', kind: 'plan' })
    const result = applyConsult(consultFor('decompose', plan.id), {
      children: [{ title: 'A', dependsOn: [1] }, { title: 'B' }]
    })
    expect(result.ok).toBe(false)
    // ⛔ All or nothing. A half-applied decomposition leaves a board that is neither the old plan nor
    // the new one, which is worse than either.
    expect(listTasks().filter((t) => t.parentTaskId === plan.id)).toHaveLength(0)
    expect(getTask(plan.id)?.status).not.toBe('completed')
  })

  it('propagates piece settings and constraints to child tasks', () => {
    const plan = createTask({
      title: 'Plan with piece preferences',
      kind: 'plan',
      constraints: {
        piecePriority: 'P1',
        pieceLimit: 3,
        pieceFinishPolicy: 'commit-and-merge',
        pieceSessionSharing: 'on',
        pieceConstraints: {
          workerIds: ['w1', 'w2'],
          modelsByWorker: { w1: 'm1' }
        }
      }
    })
    const result = applyConsult(consultFor('decompose', plan.id), {
      children: [
        { title: 'Piece 1' },
        { title: 'Piece 2', dependsOn: [0] }
      ]
    })
    expect(result.ok, result.reason).toBe(true)
    const children = listTasks().filter((t) => t.parentTaskId === plan.id)
    expect(children).toHaveLength(2)
    expect(children.every((c) => c.priority === 'P1')).toBe(true)
    expect(children.every((c) => c.finishPolicy === 'commit-and-merge')).toBe(true)
    expect(children.every((c) => c.sessionSharing === 'on')).toBe(true)
    expect(children.every((c) => c.constraints.workerIds?.[0] === 'w1')).toBe(true)
    expect(children.every((c) => c.constraints.modelsByWorker?.w1 === 'm1')).toBe(true)
  })

  it('respects pieceLimit cap during decomposition validation', () => {
    const plan = createTask({
      title: 'Plan with tight limit',
      kind: 'plan',
      constraints: {
        pieceLimit: 2
      }
    })
    const result = applyConsult(consultFor('decompose', plan.id), {
      children: [
        { title: 'Piece 1' },
        { title: 'Piece 2' },
        { title: 'Piece 3' }
      ]
    })
    expect(result.ok).toBe(false)
    expect(result.reason).toContain('exceeds the cap of 2')
  })
})

describe('the gate moves an agent-filed task somewhere definite', () => {
  const filed = () =>
    createTask({ title: `agent idea ${Math.random().toString(36).slice(2, 8)}`, status: 'paused_user' })

  it('accepting admits it', () => {
    const task = filed()
    expect(applyConsult(consultFor('gate', task.id), { verdict: 'accept', why: 'small' }).ok).toBe(true)
    expect(getTask(task.id)?.status).toBe('ready')
  })

  it('rescoping renames it and admits it', () => {
    const task = filed()
    applyConsult(consultFor('gate', task.id), { verdict: 'rescope', title: 'narrower idea' })
    expect(getTask(task.id)?.title).toBe('narrower idea')
    expect(getTask(task.id)?.status).toBe('ready')
  })

  it('rejecting cancels rather than deletes', () => {
    // ⛔ Plan §7.4. A rejected idea is evidence about how the fleet behaves, and the only tier that
    // can delete anything is a person.
    const task = filed()
    applyConsult(consultFor('gate', task.id), { verdict: 'reject', why: 'duplicate' })
    const after = getTask(task.id)
    expect(after?.status).toBe('cancelled')
    expect(after?.deletedAt).toBeNull()
    expect(messagesFor(task.id).some((m) => m.detail?.includes('duplicate'))).toBe(true)
  })

  it('a malformed verdict changes nothing', () => {
    const task = filed()
    expect(applyConsult(consultFor('gate', task.id), { verdict: 'maybe' }).ok).toBe(false)
    expect(getTask(task.id)?.status).toBe('paused_user')
  })
})

describe('triage', () => {
  it('a rewrite becomes the instruction the next run receives', () => {
    const task = createTask({ title: 'keeps failing', prompt: 'do the thing' })
    const result = applyConsult(consultFor('triage', task.id), {
      action: 'rewrite',
      prompt: 'do the thing, but install the dependencies first',
      why: 'it failed on a missing module twice'
    })
    expect(result.ok).toBe(true)
    expect(getTask(task.id)?.status).toBe('ready')

    const ctrl = messagesFor(task.id).filter((m) => m.role === 'controller')
    expect(ctrl.at(-1)?.text).toContain('install the dependencies first')
    // Where it came from is on the record, so nobody later reads it as something the operator typed.
    expect(messagesFor(task.id).some((m) => m.text.startsWith('Controller rewrote'))).toBe(true)
  })

  it('refuses to escalate to a model the cost model cannot price, and changes nothing', () => {
    const task = createTask({ title: 'also keeps failing' })
    const result = applyConsult(consultFor('triage', task.id), {
      action: 'escalate',
      model: 'claude-omega-9'
    })
    expect(result.ok).toBe(false)
    expect(getTask(task.id)?.constraints.model).toBeUndefined()
  })
})

describe('the fallbacks, which are what happens most of the time', () => {
  it('never invents a decomposition — it asks a person', () => {
    // ⛔ A made-up plan looks exactly like a real one on a board, which is why this is the one
    // fallback that must refuse to guess.
    const plan = createTask({ title: 'undecomposable for now', kind: 'plan' })
    const outcome = fallbackFor(consultFor('decompose', plan.id))
    expect(listTasks().filter((t) => t.parentTaskId === plan.id)).toHaveLength(0)
    expect(getTask(plan.id)?.status).toBe('awaiting_human')
    expect(outcome).toContain('person')
  })

  it('hands an ungated agent-filed task to a person when no controller is available', () => {
    const task = createTask({ title: 'ungated idea', status: 'paused_user' })
    fallbackFor(consultFor('gate', task.id))
    expect(getTask(task.id)?.status).toBe('awaiting_human')
  })

  it('parks a repeatedly failing task for a person and says so on the task', () => {
    const task = createTask({ title: 'untriaged' })
    fallbackFor(consultFor('triage', task.id))
    expect(getTask(task.id)?.status).toBe('awaiting_human')
    expect(messagesFor(task.id).some((m) => /no controller was available/.test(m.text))).toBe(true)
  })

  it('has a deterministic answer for routing that needed no controller at all', () => {
    const task = createTask({ title: 'routable' })
    expect(fallbackFor(consultFor('route', task.id))).toContain('highest-scoring')
    // ⚠️ And it does not touch the task: the arithmetic already had the answer.
    expect(getTask(task.id)?.status).toBe('ready')
  })

  it('does not fall over when the task is already gone', () => {
    expect(fallbackFor(consultFor('triage', 'a-task-that-never-existed'))).toContain('gone')
  })
})

describe('initial task prompt message recording', () => {
  it('records initial title as a human message when created by a human without prompt', () => {
    const task = createTask({ title: 'Fix something', createdBy: { kind: 'human' } })
    const msgs = messagesFor(task.id)
    expect(msgs).toHaveLength(1)
    expect(msgs[0]?.role).toBe('human')
    expect(msgs[0]?.text).toBe('Fix something')
  })

  it('records explicit prompt as a human message when prompt is provided', () => {
    const task = createTask({ title: 'Short title', prompt: 'Detailed instruction', createdBy: { kind: 'human' } })
    const msgs = messagesFor(task.id)
    expect(msgs).toHaveLength(1)
    expect(msgs[0]?.role).toBe('human')
    expect(msgs[0]?.text).toBe('Detailed instruction')
  })

  it('records controller role when created by controller', () => {
    const task = createTask({ title: 'Controller task', createdBy: { kind: 'controller' } })
    const msgs = messagesFor(task.id)
    expect(msgs).toHaveLength(1)
    expect(msgs[0]?.role).toBe('controller')
    expect(msgs[0]?.text).toBe('Controller task')
  })

  it('records agent role when created by an agent', () => {
    const task = createTask({
      title: 'Agent subtask',
      createdBy: { kind: 'agent', workerId: 'w1', sessionId: 's1', runId: 'r1' }
    })
    const msgs = messagesFor(task.id)
    expect(msgs).toHaveLength(1)
    expect(msgs[0]?.role).toBe('agent')
    expect(msgs[0]?.text).toBe('Agent subtask')
  })
})

/**
 * The one-line label, and the thing it must never do.
 *
 * ⛔ **`title` is the prompt.** `promptFor()` sends it to the agent verbatim and the task form files
 * an entire textarea into it, so the whole design rests on the summary living somewhere else and the
 * prompt surviving untouched. Every assertion here that looks redundant is checking exactly that: a
 * label was written, *and* the instruction is still the instruction.
 */
describe('the summarised title', () => {
  /** A prompt of the shape that made this feature necessary: an instruction, not a name. */
  const LONG =
    'I wonder if we can use an AI-summarized title for each task, because each task description ' +
    'is lengthy and the board is unreadable. One way is to use the judgment call to produce it in ' +
    'JSON, not just the routing decision.'

  const AGENT = { kind: 'agent', workerId: 'w1', sessionId: 's1', runId: 'r1' } as const

  it('takes a one-line answer and leaves the prompt exactly as it was', () => {
    const task = createTask({ title: LONG })
    const result = applyConsult(consultFor('title', task.id), {
      summary: 'Use AI-summarised titles on the task board'
    })

    expect(result.ok).toBe(true)
    const after = getTask(task.id)
    expect(after?.titleSummary).toBe('Use AI-summarised titles on the task board')
    // ⛔ The point of the whole exercise. A summary that shortened this would have shortened what
    // the agent is told to do.
    expect(after?.title).toBe(LONG)
  })

  it('refuses a summary longer than a summary, rather than cutting it off', () => {
    // ⛔ Rejected, not truncated: a label cut mid-word is indistinguishable from a bug in the table,
    // where falling back to the prompt is at least honest about what it is showing.
    expect(validateTitleSummary({ summary: 'x'.repeat(MAX_TITLE_SUMMARY + 1) })).toBeNull()
    expect(validateTitleSummary({ summary: 'x'.repeat(MAX_TITLE_SUMMARY) })).toHaveLength(
      MAX_TITLE_SUMMARY
    )
  })

  it('refuses a paragraph, because keeping its first line would keep half an answer', () => {
    expect(validateTitleSummary({ summary: 'A label\n\nand some reasoning about it' })).toBeNull()
  })

  it('refuses an empty, blank, or non-string one', () => {
    expect(validateTitleSummary({})).toBeNull()
    expect(validateTitleSummary({ summary: '   ' })).toBeNull()
    expect(validateTitleSummary({ summary: 42 })).toBeNull()
  })

  it('fails the dedicated consult when nothing usable came back, since it has no other content', () => {
    const task = createTask({ title: LONG })
    const result = applyConsult(consultFor('title', task.id), { summary: '' })
    expect(result.ok).toBe(false)
    expect(getTask(task.id)?.titleSummary).toBeNull()
  })

  it('changes nothing and says nothing when no controller answers', () => {
    const task = createTask({ title: LONG })
    const before = messagesFor(task.id).length
    const outcome = fallbackFor(consultFor('title', task.id))

    expect(outcome).toContain('prompt')
    expect(getTask(task.id)?.titleSummary).toBeNull()
    // ⛔ Silent on purpose, and the only fallback in this file that is. Every other one has something
    // a person needs to know; this would put a note on every long task about a question the operator
    // never saw the point of having asked.
    expect(messagesFor(task.id)).toHaveLength(before)
  })

  /**
   * t440: `questionStillStands` had no branch for `title` and fell through to `triage`'s gate, which
   * only accepts `awaiting_human` or `failed`. A label is asked about a task while it is doing its
   * ordinary work — `ready`, `assigned`, `running` — so almost every title consult was dropped as
   * "overtaken" before the controller was ever asked, and the ledger read as nearly every label
   * failing.
   */
  it('still stands while the labelled task is doing its ordinary work', () => {
    const task = createTask({ title: LONG })
    for (const status of ['ready', 'assigned', 'running'] as const) {
      setStatus(task.id, status)
      expect(questionStillStands(consultFor('title', task.id))).toEqual({ ok: true, reason: '' })
    }
  })

  it('is overtaken once the labelled task is actually finished', () => {
    const task = createTask({ title: LONG })
    for (const status of ['completed', 'cancelled', 'failed'] as const) {
      setStatus(task.id, status)
      expect(questionStillStands(consultFor('title', task.id)).ok).toBe(false)
    }
  })

  /**
   * The label riding along on the four questions that were being asked anyway.
   *
   * ⛔ **It must never be able to fail one of them.** Those four decide where work goes; a controller
   * that writes a forty-word "summary" beside a valid verdict has to lose the summary, not the
   * verdict.
   */
  it('is stored beside a gate verdict', () => {
    const task = createTask({
      title: 'Investigate whether the quota poller can read a 7-day window without spending a turn',
      createdBy: AGENT
    })
    const result = applyConsult(consultFor('gate', task.id), {
      verdict: 'accept',
      why: 'cheap and read-only',
      summary: 'Read the 7-day quota window for free'
    })

    expect(result.ok).toBe(true)
    expect(getTask(task.id)?.titleSummary).toBe('Read the 7-day quota window for free')
    expect(getTask(task.id)?.status).toBe('ready')
  })

  it('goes with the new title on a rescope rather than being dropped by it', () => {
    // ⛔ `updateTask` clears a summary whenever the title changes under it. A rescope changes the
    // title *and* supplies the label for it, so the two have to land in one write or the label is
    // lost the instant it is stored.
    const task = createTask({
      title: 'Rewrite the entire scheduler so that it never has to make a routing decision at all',
      createdBy: AGENT
    })
    const result = applyConsult(consultFor('gate', task.id), {
      verdict: 'rescope',
      title: 'Add a tie-break term to the router',
      why: 'the filed version is a rewrite',
      summary: 'Add a router tie-break'
    })

    expect(result.ok).toBe(true)
    const after = getTask(task.id)
    expect(after?.title).toBe('Add a tie-break term to the router')
    expect(after?.titleSummary).toBe('Add a router tie-break')
  })

  it('is discarded without taking the decision down with it', () => {
    const task = createTask({
      title: 'Work out why the estimator reads every Antigravity run as a runaway at four times',
      createdBy: AGENT
    })
    const result = applyConsult(consultFor('gate', task.id), {
      verdict: 'accept',
      why: 'worth doing',
      summary: 'x'.repeat(MAX_TITLE_SUMMARY + 1)
    })

    // ⛔ The verdict landed; only the label was lost.
    expect(result.ok).toBe(true)
    expect(getTask(task.id)?.status).toBe('ready')
    expect(getTask(task.id)?.titleSummary).toBeNull()
  })
})

describe('a label and the text it describes', () => {
  it('is dropped when the prompt is rewritten under it', () => {
    // ⛔ A label is a claim about a particular piece of text. Once an operator edits that text, the
    // old one-line description describes work nobody asked for any more — and the board would go on
    // presenting it as though somebody had.
    const task = createTask({ title: 'Something long enough to be worth labelling at all, honestly' })
    updateTask(task.id, { titleSummary: 'The old label' })
    expect(getTask(task.id)?.titleSummary).toBe('The old label')

    updateTask(task.id, { title: 'Something else entirely' })
    expect(getTask(task.id)?.titleSummary).toBeNull()
  })

  it('survives an edit that does not touch the title', () => {
    const task = createTask({ title: 'Something long enough to be worth labelling at all, honestly' })
    updateTask(task.id, { titleSummary: 'The label' })
    updateTask(task.id, { priority: 'P1' })
    expect(getTask(task.id)?.titleSummary).toBe('The label')
  })
})

describe('the dedicated question', () => {
  it('carries the prompt, and says that nothing it returns can change the work', () => {
    const task = createTask({ title: 'A'.repeat(TITLE_SUMMARY_THRESHOLD + 10) })
    const question = titleQuestion(task)

    expect(question).toContain('A'.repeat(TITLE_SUMMARY_THRESHOLD + 10))
    expect(question).toContain(String(MAX_TITLE_SUMMARY))
    // ⚠️ Asserted because it is true of the code as well as the prose: `applyTitle` writes
    // `titleSummary` and touches nothing else. A controller that believed otherwise would set about
    // improving the task instead of naming it.
    expect(question).toContain('changes a label and nothing else')
  })
})

describe('validateRoute', () => {
  const candidates = [
    { workerId: 'w1', model: 'claude-sonnet-5', score: 0.9 },
    { workerId: 'w1', model: 'claude-haiku-4', score: 0.6 },
    { workerId: 'w2', model: 'gemini-2.5-flash', score: 0.7 }
  ]

  it('a {workerId, model} answer validates', () => {
    const res = validateRoute({ workerId: 'w1', model: 'claude-haiku-4', why: 'cheaper' }, candidates)
    expect(res.ok).toBe(true)
    if (res.ok) {
      expect(res.value.workerId).toBe('w1')
      expect(res.value.model).toBe('claude-haiku-4')
      expect(res.value.why).toBe('cheaper')
    }
  })

  it('an unlisted pair is rejected', () => {
    const res = validateRoute({ workerId: 'w1', model: 'claude-opus-4', why: 'best' }, candidates)
    expect(res.ok).toBe(false)
    if (!res.ok) {
      expect(res.reason).toContain('claude-opus-4')
    }
  })

  it('a bare workerId resolves to that worker’s best pair', () => {
    // w1 has two models: claude-sonnet-5 (0.9) and claude-haiku-4 (0.6)
    const res = validateRoute({ workerId: 'w1', why: 'best worker' }, candidates)
    expect(res.ok).toBe(true)
    if (res.ok) {
      expect(res.value.workerId).toBe('w1')
      expect(res.value.model).toBe('claude-sonnet-5')
    }
  })
})

describe('cross-project admission gate (t1466 regression guard)', () => {
  it('holds cross-project filings as draft with zero controller gate consults, then promotes cleanly', async () => {
    const { mkdirSync } = await import('node:fs')
    const rootA = join(dir, 'gate-proj-a')
    const rootB = join(dir, 'gate-proj-b')
    mkdirSync(rootA, { recursive: true })
    mkdirSync(rootB, { recursive: true })
    const projA = addProject({ root: rootA, name: 'naria_photobook', vcs: 'none' })
    const projB = addProject({ root: rootB, name: 'photo_keeper', vcs: 'none' })

    const conv = createTask({
      title: 'Create calendar in Shutterfly',
      projectId: projA.id,
      kind: 'conversation',
      status: 'ready'
    })
    const crossTask = createTask({
      title: 'Add Shutterfly upload to photo_keeper',
      projectId: projB.id,
      parentTaskId: conv.id,
      status: 'paused_user'
    })

    // ⛔ Cross-project tasks skip the controller gate where an out-of-context consult can reject
    // user-requested work (`t1466`), and auto-admit as `ready` now that `draft` is removed.
    const risk = riskOf(crossTask)
    expect(risk.gate).toBe('auto')
    expect(risk.why).toContain('photo_keeper')
    expect(risk.why).toContain('naria_photobook')

    admitAgentTask(crossTask.id)
    expect(getTask(crossTask.id)?.status).toBe('ready')
    expect(messagesFor(crossTask.id).some((m) => m.text === 'Admitted automatically')).toBe(true)
    const consults = db().prepare("select * from consults where subject_id = ? and kind = 'gate'").all(crossTask.id)
    expect(consults).toHaveLength(0)
  })

  it('keeps lineage depth > 2 at human gate even across projects', async () => {
    const { mkdirSync } = await import('node:fs')
    const rootA = join(dir, 'depth-proj-a')
    const rootB = join(dir, 'depth-proj-b')
    mkdirSync(rootA, { recursive: true })
    mkdirSync(rootB, { recursive: true })
    const projA = addProject({ root: rootA, name: 'depth_a', vcs: 'none' })
    const projB = addProject({ root: rootB, name: 'depth_b', vcs: 'none' })

    const g0 = createTask({ title: 'gen 0', projectId: projA.id, status: 'ready' })
    const g1 = createTask({ title: 'gen 1', projectId: projA.id, parentTaskId: g0.id, status: 'ready' })
    const g2 = createTask({ title: 'gen 2', projectId: projA.id, parentTaskId: g1.id, status: 'ready' })
    const g3 = createTask({ title: 'gen 3 cross', projectId: projB.id, parentTaskId: g2.id, status: 'paused_user' })
    expect(riskOf(g3).gate).toBe('human')
  })

  it('frames same-project conversation follow-ups accurately in gateQuestion', () => {
    const conv = createTask({ title: 'Interactive thread', kind: 'conversation', status: 'ready' })
    const followUp = createTask({ title: 'Small fix in same project', parentTaskId: conv.id, status: 'paused_user' })
    const q = gateQuestion(followUp, 'writes to a repository')
    expect(q).toContain('interactive conversation')
    expect(q).not.toContain('Cheap to reject')
  })

  it('auto-admits same-project follow-ups from interactive conversations while keeping safety gates (t1615)', () => {
    const conv = createTask({ title: 'User chat', kind: 'conversation', status: 'ready' })
    const followUp = createTask({ title: 'Scheduled reminder', parentTaskId: conv.id, status: 'paused_user', notBefore: Date.now() + 86_400_000 })
    expect(riskOf(followUp)).toEqual({
      gate: 'auto',
      why: `filed during interactive conversation t${conv.seq}`
    })
    admitAgentTask(followUp.id)
    expect(getTask(followUp.id)?.status).toBe('scheduled')

    // Lineage depth > 2 stays at human gate even from a conversation.
    const g0 = createTask({ title: 'g0 conv', kind: 'conversation', status: 'ready' })
    const g1 = createTask({ title: 'g1', parentTaskId: g0.id, status: 'ready' })
    const g2 = createTask({ title: 'g2', parentTaskId: g1.id, status: 'ready' })
    const g3 = createTask({ title: 'g3', parentTaskId: g2.id, status: 'paused_user' })
    expect(riskOf(g3).gate).toBe('human')

    // Explicit budget overrun on a conversation still hits the controller gate.
    const budgetedConv = createTask({ title: 'Budgeted conv', kind: 'conversation', status: 'ready', budgetTokens: 1 })
    const overBudget = createTask({ title: 'Expensive follow-up', parentTaskId: budgetedConv.id, status: 'paused_user' })
    expect(riskOf(overBudget).gate).toBe('controller')

    // Autonomous work-parent follow-up with commit/push mandate stays on controller gate.
    const workParent = createTask({ title: 'Autonomous work', kind: 'work', status: 'ready' })
    const workChild = createTask({ title: 'Autonomous child', parentTaskId: workParent.id, status: 'paused_user' })
    expect(riskOf(workChild).gate).toBe('controller')
  })

  it('keeps future-scheduled tasks in scheduled when gate accepts or rescopes them (t1615)', () => {
    const future = Date.now() + 86_400_000
    const accepted = createTask({ title: 'Gated scheduled accept', status: 'paused_user', notBefore: future })
    expect(applyConsult(consultFor('gate', accepted.id), { verdict: 'accept', why: 'ok' }).ok).toBe(true)
    expect(getTask(accepted.id)?.status).toBe('scheduled')

    const rescoped = createTask({ title: 'Gated scheduled rescope', status: 'paused_user', notBefore: future })
    expect(
      applyConsult(consultFor('gate', rescoped.id), {
        verdict: 'rescope',
        title: 'Narrower scheduled task',
        why: 'trimmed'
      }).ok
    ).toBe(true)
    expect(getTask(rescoped.id)?.status).toBe('scheduled')
  })
})
