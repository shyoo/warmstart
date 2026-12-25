import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import type { Task } from '@shared/tasks.js'
import type { Worker } from '@shared/protocol.js'

/**
 * An agent asking for a directory, and an operator whose answer can actually give it one.
 *
 * ⛔ **The hole was never that the agent could not ask.** Measured on t469, 2026-09-15: codex asked
 * *"Grant write access to `C:\Dev\warmstart-site\.git` so the completed changes can be committed"*,
 * the card reached the operator, and they answered *"Continue."* — and nothing changed, because no
 * sentence a person types into a thread widens a sandbox. The run was abandoned and the work redone
 * on another worker. A question whose only useful answer is out of the answerer's reach costs a
 * person's attention and returns nothing.
 *
 * ⛔ **And granting one cannot reach the process that asked**, which is why the *success* path here
 * ends the run. A sandbox fixes what it may write before the first token; the grant is a fact about
 * the next process. What is pinned below is mostly the asymmetry: a grant is terminal and requeues,
 * and every other outcome — refused, wrong path, already granted — leaves the turn open, because
 * none of them is a reason to throw a turn away.
 */

let dir: string
let outside: string
let db: typeof import('./db.js')
let workers: typeof import('./workers.js')
let tasks: typeof import('./tasks.js')
let questions: typeof import('./questions.js')
let attachments: typeof import('./attachments.js')
let dirgrants: typeof import('./dirgrants.js')
let sessions: typeof import('./sessions.js')
let scheduler: typeof import('./scheduler.js')
let agentcli: typeof import('./agentcli.js')
let api: typeof import('./api.js')
let settings: typeof import('./settings.js')

let claude: Worker
let seq = 0

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-dirgrants-'))
  outside = join(dir, 'a-second-repo')
  mkdirSync(outside, { recursive: true })
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  workers = await import('./workers.js')
  tasks = await import('./tasks.js')
  questions = await import('./questions.js')
  attachments = await import('./attachments.js')
  dirgrants = await import('./dirgrants.js')
  sessions = await import('./sessions.js')
  scheduler = await import('./scheduler.js')
  agentcli = await import('./agentcli.js')
  api = await import('./api.js')
  settings = await import('./settings.js')
  const { claudeCode } = await import('./adapters/claude-code.js')
  claudeCode.isInstalled = () => true
  db.openDb(join(dir, 'dirgrants.db'))
  claude = workers.createWorker({ adapterId: 'claude-code', label: 'dirgrants-1', enabled: true })
})

afterEach(() => {
  settings.setSetting('directoryAccessMode', 'confirm')
})

afterAll(() => {
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // A held file handle on Windows is not a test failure.
  }
})

/** A task with a live session and an open run — the state an agent is in when a write is refused. */
function working(): { task: Task; runId: string; sessionId: string } {
  const sessionId = `44444444-5555-6666-7777-${String(++seq).padStart(12, '0')}`
  const task = tasks.createTask({ title: `needs a folder ${seq}`, status: 'ready' })
  db.db()
    .prepare(
      `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
       values (?, ?, 'claude-code', 'stream', null, ?, 'live', 'work', ?)`
    )
    .run(sessionId, claude.id, join(dir, 'workspace'), Date.now())
  const run = tasks.startRun({
    taskId: task.id,
    workerId: claude.id,
    sessionId,
    projectId: null,
    quotaUnverified: true,
    costModelId: null
  })
  tasks.setStatus(task.id, 'running', { assignee: claude.id })
  return { task, runId: run.id, sessionId }
}

/**
 * Answer the one open question on this task, the way the operator's card does.
 *
 * ⚠️ Polls for the row rather than assuming it is there: `requestDirectory` does not resolve until
 * somebody answers, so the call and the answer genuinely overlap in time.
 */
async function answerWith(taskId: string, optionId: string, text?: string): Promise<void> {
  for (let attempt = 0; attempt < 200; attempt++) {
    const open = questions.questionsForTask(taskId).find((q) => !q.answeredAt && !q.parkedAt)
    if (open) {
      questions.answerQuestion(open.id, { optionIds: [optionId], text: text ?? null })
      return
    }
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
  throw new Error('no question was ever raised')
}

describe('an agent asking the operator for a directory', () => {
  it('records the grant as a folder on the task, which is what makes it outlive this run', async () => {
    const { task, runId, sessionId } = working()
    const asked = dirgrants.requestDirectory({
      sessionId,
      path: outside,
      reason: 'the change has to be committed in the second repository',
      state: 'Everything in the workspace is done; only the second repo is left.'
    })
    await answerWith(task.id, 'grant')
    const answer = await asked

    expect(answer.ok).toBe(true)
    // ⭐ The same `folder` attachment the composer writes, so `grantedDirsFor` re-grants it on every
    //    later run and down every lineage — the t462 rule, reached from the agent's side.
    expect(attachments.grantedDirsFor(task.id)).toEqual([outside])
    const piece = tasks.createTask({ title: 'a piece of it', parentTaskId: task.id, status: 'ready' })
    expect(attachments.grantedDirsFor(piece.id)).toEqual([outside])
    // ⛔ The run is over. A sandbox cannot be widened once its process has started, so an approval
    //    that returned into this turn would be an approval the agent could not use.
    const after = tasks.requireRun(runId)
    expect(after.endedAt).not.toBeNull()
    expect(after.outcome).toBe('blocked')
    expect(answer.reply).toContain('STOP HERE')
  })

  it('requeues the task itself, so the operator does not have to start it a second time', async () => {
    const { task, sessionId } = working()
    const asked = dirgrants.requestDirectory({ sessionId, path: outside, reason: 'to commit there' })
    await answerWith(task.id, 'grant')
    expect((await asked).ok).toBe(true)
    // ⛔ `ready`, not `awaiting_human`. The person answered; asking them to press resume as well
    //    would be asking the same question twice.
    expect(tasks.requireTask(task.id).status).toBe('ready')
  })

  it('carries the state note as the handoff, because the next run is a resume and is not re-briefed', async () => {
    const { task, sessionId } = working()
    const asked = dirgrants.requestDirectory({
      sessionId,
      path: outside,
      reason: 'to commit there',
      state: 'Site copy is rewritten and builds; only the commit is left.'
    })
    await answerWith(task.id, 'grant')
    await asked
    expect(tasks.requireTask(task.id).handoffNote).toContain('only the commit is left')
    // ⚠️ And an undelivered instruction naming what changed, which the handoff deliberately is not:
    //    a resumed prompt does not restate the task, so arriving without being told the grant
    //    landed is arriving without knowing why it was restarted.
    const outstanding = tasks
      .messagesFor(task.id)
      .filter((m) => m.role === 'human' && m.deliveredAt === null)
    expect(outstanding.some((m) => m.text.includes(outside))).toBe(true)
  })

  /**
   * ⛔ **Every refusal below leaves the turn open**, and that is the whole asymmetry of this tool.
   * Ending a run because a path was mistyped would throw away work over a typo.
   */
  it('lets the work carry on when the operator says no, and passes their reason through', async () => {
    const { task, runId, sessionId } = working()
    const asked = dirgrants.requestDirectory({ sessionId, path: outside, reason: 'to commit there' })
    await answerWith(task.id, 'refuse', 'Not that one — it is somebody else’s checkout.')
    const answer = await asked

    expect(answer.ok).toBe(false)
    expect(answer.reply).toContain('somebody else')
    expect(attachments.grantedDirsFor(task.id)).toEqual([])
    expect(tasks.requireRun(runId).endedAt).toBeNull()
  })

  it('refuses a path that is not a directory here, before a person is interrupted', async () => {
    const { task, sessionId } = working()
    const answer = await dirgrants.requestDirectory({
      sessionId,
      path: join(dir, 'no-such-folder'),
      reason: 'to commit there'
    })
    expect(answer.ok).toBe(false)
    expect(answer.reply).toMatch(/not a directory/i)
    // ⛔ Nobody was asked. A grant naming nothing is a flag codex refuses to start with, so a path
    //    that is wrong now is a failed dispatch later — and it is the agent's to fix, not a
    //    person's to adjudicate.
    expect(questions.questionsForTask(task.id)).toEqual([])
  })

  it('refuses a relative path rather than guessing what it is relative to', async () => {
    const { task, sessionId } = working()
    const answer = await dirgrants.requestDirectory({
      sessionId,
      path: 'a-second-repo',
      reason: 'to commit there'
    })
    expect(answer.ok).toBe(false)
    expect(answer.reply).toMatch(/absolute/i)
    expect(questions.questionsForTask(task.id)).toEqual([])
  })

  /**
   * ⛔ **The loop guard, and it is the invariant rather than a nicety** (AGENTS.md: a decision
   * re-evaluated before its action lands is a loop). The resumed run arrives holding a conversation
   * in which it asked for this directory; if asking again could raise a second card, an agent that
   * misread one error would spend the operator's attention over and over. The evidence that the ask
   * landed is the grant itself, and it is read before anything else happens.
   */
  it('refuses a directory this task already has, without asking anyone again', async () => {
    const { task, sessionId } = working()
    const first = dirgrants.requestDirectory({ sessionId, path: outside, reason: 'to commit there' })
    await answerWith(task.id, 'grant')
    await first

    const { sessionId: second, task: secondTask } = working()
    // The second turn is on its own task, so give that task the same grant and ask again from it.
    const folder = attachments.createFolderAttachment(outside)
    tasks.addMessage(secondTask.id, 'system', 'granted earlier', null, [folder.id])
    const raisedBefore = questions.questionsForTask(secondTask.id).length
    const answer = await dirgrants.requestDirectory({
      sessionId: second,
      path: outside,
      reason: 'to commit there'
    })
    expect(answer.ok).toBe(false)
    expect(answer.reply).toMatch(/already granted/i)
    expect(questions.questionsForTask(secondTask.id).length).toBe(raisedBefore)
  })

  it('refuses a directory inside the workspace, which was writable all along', async () => {
    const { task, sessionId } = working()
    const inside = join(dir, 'workspace', 'src')
    mkdirSync(inside, { recursive: true })
    const answer = await dirgrants.requestDirectory({
      sessionId,
      path: inside,
      reason: 'to write a file there'
    })
    expect(answer.ok).toBe(false)
    expect(answer.reply).toMatch(/already writable/i)
    expect(questions.questionsForTask(task.id)).toEqual([])
  })

  /**
   * ⚠️ The card is what the operator actually decides on, so what it says is behaviour. A grant
   * restarts the run and a restart is billed; a person clicking *yes* to a permission must not be
   * surprised by a charge.
   */
  it('tells the operator on the button that granting starts a new, billed run', async () => {
    const { task, sessionId } = working()
    const asked = dirgrants.requestDirectory({
      sessionId,
      path: outside,
      reason: 'to commit there'
    })
    let raised: ReturnType<typeof questions.questionsForTask>[number] | undefined
    for (let attempt = 0; attempt < 200 && !raised; attempt++) {
      raised = questions.questionsForTask(task.id).find((q) => !q.answeredAt && !q.parkedAt)
      if (!raised) await new Promise((resolve) => setTimeout(resolve, 5))
    }
    expect(raised?.origin).toBe('request_directory')
    expect(raised?.directory).toEqual({ path: outside, reason: 'to commit there' })
    expect(raised?.question).toContain(outside)
    expect(raised?.question).toContain('to commit there')
    const grant = raised?.options.find((o) => o.id === 'grant')
    expect(grant?.detail).toMatch(/costs tokens/i)
    await answerWith(task.id, 'refuse')
    await asked
  })

  it('defaults directoryAccessMode to confirm and sanitizes unknown values', () => {
    expect(settings.DEFAULT_SETTINGS.directoryAccessMode).toBe('confirm')
    expect(settings.setSetting('directoryAccessMode', 'trust').directoryAccessMode).toBe('trust')
    expect(
      settings.setSetting('directoryAccessMode', 'invalid' as 'confirm').directoryAccessMode
    ).toBe('confirm')
  })

  it('auto-approves requestDirectory in trust mode with no card and restarts the run', async () => {
    settings.setSetting('directoryAccessMode', 'trust')
    const { task, runId, sessionId } = working()
    const answer = await dirgrants.requestDirectory({
      sessionId,
      path: outside,
      reason: 'need original artwork references',
      state: 'Initial pass done.'
    })

    expect(answer.ok).toBe(true)
    expect(answer.reply).toContain('STOP HERE')
    expect(questions.questionsForTask(task.id)).toEqual([])
    expect(attachments.grantedDirsFor(task.id)).toEqual([outside])
    expect(tasks.requireRun(runId).outcome).toBe('blocked')
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(sessions.getSession(sessionId)?.state).toBe('closed')
    const sysMsg = tasks.messagesFor(task.id).find((m) => m.role === 'system' && m.text.includes('Auto-approved'))
    expect(sysMsg?.text).toContain('trust mode')
  })

  it('closes the pre-grant live session so the restarted run spawns fresh with --add-dir (t1469 ← t1438)', async () => {
    const { task, sessionId } = working()
    const asked = dirgrants.requestDirectory({ sessionId, path: outside, reason: 'to commit there' })
    await answerWith(task.id, 'grant')
    expect((await asked).ok).toBe(true)

    expect(sessions.getSession(sessionId)?.state).toBe('closed')
    expect(scheduler.warmSessionFor(tasks.requireTask(task.id), claude.id)).toBeNull()
  })

  it('closes the idle live session when a deferred request_directory card is granted, but keeps it warm on refuse', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })

    // 1. Grant closes the pre-grant live session before requeuing (exact t1438 23:30:37Z path).
    const granted = working()
    await agentcli.runAsHelper(granted.sessionId, () =>
      dirgrants.requestDirectory({ sessionId: granted.sessionId, path: outside, reason: 'read sibling repo' })
    )
    const grantCard = questions.questionsForTask(granted.task.id).find((q) => q.origin === 'request_directory')
    expect(grantCard).toBeDefined()
    expect(sessions.getSession(granted.sessionId)?.state).toBe('live')

    await handlers['question.answer']({ id: grantCard!.id, optionIds: ['grant'] })
    expect(tasks.requireTask(granted.task.id).status).toBe('ready')
    expect(sessions.getSession(granted.sessionId)?.state).toBe('closed')
    expect(scheduler.warmSessionFor(tasks.requireTask(granted.task.id), claude.id)).toBeNull()

    // 2. Refuse leaves the warm session alive so the follow-up turn does not pay a cold start.
    const refused = working()
    await agentcli.runAsHelper(refused.sessionId, () =>
      dirgrants.requestDirectory({ sessionId: refused.sessionId, path: outside, reason: 'read sibling repo' })
    )
    const refuseCard = questions.questionsForTask(refused.task.id).find((q) => q.origin === 'request_directory')
    expect(refuseCard).toBeDefined()

    await handlers['question.answer']({ id: refuseCard!.id, optionIds: ['refuse'] })
    expect(tasks.requireTask(refused.task.id).status).toBe('ready')
    expect(sessions.getSession(refused.sessionId)?.state).toBe('live')
    expect(scheduler.warmSessionFor(tasks.requireTask(refused.task.id), claude.id)?.id).toBe(refused.sessionId)
  })

  it('closes an idle live session when a human reply attaches a folder to a resting task', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const { task, sessionId } = working()
    await scheduler.parkForHuman(sessionId, 'waiting for folder')
    expect(sessions.getSession(sessionId)?.state).toBe('live')

    const folder = attachments.createFolderAttachment(outside)
    await handlers['task.message']({ id: task.id, text: 'Here is the repo', attachmentIds: [folder.id] })

    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(sessions.getSession(sessionId)?.state).toBe('closed')
    expect(scheduler.warmSessionFor(tasks.requireTask(task.id), claude.id)).toBeNull()
  })
})

describe('addDirectory (t1601)', () => {
  it('creates a missing directory and attaches it directly in trust mode with no question card, restarting the run', async () => {
    settings.setSetting('directoryAccessMode', 'trust')
    const { task, runId, sessionId } = working()
    const createdPath = join(dir, 'created-directly')
    const answer = await dirgrants.addDirectory({
      sessionId,
      path: createdPath,
      reason: 'new site repo',
      state: 'Plan drafted.'
    })

    expect(answer.ok).toBe(true)
    expect(answer.created).toBe(true)
    expect(answer.restarted).toBe(true)
    expect(answer.reply).toContain('Added')
    expect(answer.reply).toContain('STOP HERE')
    expect(questions.questionsForTask(task.id)).toEqual([])
    expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(createdPath.toLowerCase())
    expect(tasks.requireRun(runId).outcome).toBe('blocked')
    expect(tasks.requireTask(task.id).handoffNote).toContain('Plan drafted.')
  })

  it('attaches without ending the run in trust mode when restart is false, and enforces loop/path guards', async () => {
    settings.setSetting('directoryAccessMode', 'trust')
    const { task, runId, sessionId } = working()
    const extraDir = join(dir, 'extra-no-restart')
    const missingRefused = await dirgrants.addDirectory({
      sessionId,
      path: extraDir,
      create: false
    })
    expect(missingRefused.ok).toBe(false)
    expect(missingRefused.reply).toMatch(/does not exist/i)

    const added = await dirgrants.addDirectory({
      sessionId,
      path: extraDir,
      create: true,
      restart: false
    })
    expect(added.ok).toBe(true)
    expect(added.created).toBe(true)
    expect(added.restarted).toBe(false)
    expect(tasks.requireRun(runId).endedAt).toBeNull()
    expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(extraDir.toLowerCase())

    const duplicate = await dirgrants.addDirectory({ sessionId, path: extraDir })
    expect(duplicate.ok).toBe(false)
    expect(duplicate.reply).toMatch(/already granted/i)

    const rel = await dirgrants.addDirectory({ sessionId, path: 'relative/path' })
    expect(rel.ok).toBe(false)
    expect(rel.reply).toMatch(/absolute/i)

    const inside = join(dir, 'workspace', 'sub')
    mkdirSync(inside, { recursive: true })
    const insideErr = await dirgrants.addDirectory({ sessionId, path: inside })
    expect(insideErr.ok).toBe(false)
    expect(insideErr.reply).toMatch(/already writable/i)

    const filePath = join(dir, 'not-a-dir.txt')
    writeFileSync(filePath, 'x')
    const fileErr = await dirgrants.addDirectory({ sessionId, path: filePath })
    expect(fileErr.ok).toBe(false)
    expect(fileErr.reply).toMatch(/not a directory/i)
  })

  it('asks before creating or attaching in confirm mode, and respects refusal with reason', async () => {
    const { existsSync } = await import('node:fs')
    const { task, runId, sessionId } = working()
    const rejectedDir = join(dir, 'confirm-rejected')

    const asked = dirgrants.addDirectory({
      sessionId,
      path: rejectedDir,
      create: true,
      reason: 'create asset cache',
      restart: false
    })
    await answerWith(task.id, 'refuse', 'Use the workspace tmp folder instead.')
    const res = await asked

    expect(res.ok).toBe(false)
    expect(res.created).toBe(false)
    expect(res.reply).toContain('Use the workspace tmp folder instead.')
    expect(existsSync(rejectedDir)).toBe(false)
    expect(attachments.grantedDirsFor(task.id)).toEqual([])
    expect(tasks.requireRun(runId).endedAt).toBeNull()
  })

  it('creates and attaches a missing directory once granted live in confirm mode', async () => {
    const { existsSync } = await import('node:fs')
    const { task, runId, sessionId } = working()
    const allowedDir = join(dir, 'confirm-allowed-live')

    const asked = dirgrants.addDirectory({
      sessionId,
      path: allowedDir,
      create: true,
      reason: 'store generated assets',
      restart: false
    })
    await answerWith(task.id, 'grant')
    const res = await asked

    expect(res.ok).toBe(true)
    expect(res.created).toBe(true)
    expect(res.restarted).toBe(false)
    expect(existsSync(allowedDir)).toBe(true)
    expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(allowedDir.toLowerCase())
    expect(tasks.requireRun(runId).endedAt).toBeNull()
  })

  it('defers creation until grant answer in confirm mode for warmstart-agent helper calls', async () => {
    const { existsSync } = await import('node:fs')
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const { task, sessionId } = working()
    const deferredDir = join(dir, 'confirm-allowed-deferred')

    const res = await agentcli.runAsHelper(sessionId, () =>
      dirgrants.addDirectory({
        sessionId,
        path: deferredDir,
        create: true,
        reason: 'deferred asset dir',
        state: 'Ready to write.'
      })
    )
    expect(res.ok).toBe(true)
    expect(res.created).toBe(false)
    expect(res.reply).toContain('STOP HERE')
    expect(existsSync(deferredDir)).toBe(false)

    const card = questions.questionsForTask(task.id).find((q) => q.origin === 'request_directory')
    expect(card?.directory).toEqual({ path: deferredDir, reason: 'deferred asset dir', create: true })

    await handlers['question.answer']({ id: card!.id, optionIds: ['grant'] })
    expect(existsSync(deferredDir)).toBe(true)
    expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(deferredDir.toLowerCase())
    expect(tasks.requireTask(task.id).status).toBe('ready')
  })
})
