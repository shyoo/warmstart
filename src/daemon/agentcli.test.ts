import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import type { Task } from '@shared/tasks.js'
import type { Worker } from '@shared/protocol.js'

/**
 * `warmstart-agent`: the worker tier for an agent with no MCP, reached with a per-session token.
 *
 * ⛔ What is pinned here is mostly what an agent token must **not** open — the daemon's own token's
 * door, a method outside the worker tier, a card worded as a grant, another session's run, a run that
 * has already ended — and the one behaviour that differs from MCP on purpose: a wait on a person is
 * filed and the run ends, because a vendor's shell tool will not hold a command open for an hour.
 */

let dir: string
let outside: string
let db: typeof import('./db.js')
let workers: typeof import('./workers.js')
let tasks: typeof import('./tasks.js')
let questions: typeof import('./questions.js')
let agentcli: typeof import('./agentcli.js')
let attachments: typeof import('./attachments.js')
let turnend: typeof import('./turnend.js')
let prompt: typeof import('./prompt.js')
let server: import('./server.js').DaemonServer

let agy: Worker
let seq = 0

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-agentcli-'))
  outside = join(dir, 'elsewhere')
  mkdirSync(outside)
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  workers = await import('./workers.js')
  tasks = await import('./tasks.js')
  questions = await import('./questions.js')
  agentcli = await import('./agentcli.js')
  attachments = await import('./attachments.js')
  turnend = await import('./turnend.js')
  prompt = await import('./prompt.js')
  const { antigravityCli } = await import('./adapters/antigravity-cli.js')
  antigravityCli.isInstalled = () => true
  db.openDb(join(dir, 'agentcli.db'))
  agy = workers.createWorker({ adapterId: 'antigravity-cli', label: 'agentcli-1', enabled: true })
  const { startServer } = await import('./server.js')
  server = await startServer('the-daemons-own-token', { version: 'test', startedAt: Date.now() })
})

afterAll(async () => {
  await server?.close()
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // A held file handle on Windows is not a test failure.
  }
})

/** A task with a live MCP-less session, an open run, and a token for that session's helper. */
function working(): { task: Task; runId: string; sessionId: string; token: string } {
  const sessionId = `66666666-7777-8888-9999-${String(++seq).padStart(12, '0')}`
  const task = tasks.createTask({ title: `helper ${seq}`, status: 'ready' })
  const cwd = join(dir, `ws${seq}`)
  mkdirSync(cwd)
  db.db()
    .prepare(
      `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
       values (?, ?, 'antigravity-cli', 'stream', null, ?, 'live', 'work', ?)`
    )
    .run(sessionId, agy.id, cwd, Date.now())
  const run = tasks.startRun({
    taskId: task.id,
    workerId: agy.id,
    sessionId,
    projectId: null,
    quotaUnverified: true,
    costModelId: null
  })
  tasks.setStatus(task.id, 'running', { assignee: agy.id })
  return { task, runId: run.id, sessionId, token: agentcli.mintAgentToken(sessionId) }
}

async function call(token: string, method: string, params: Record<string, unknown> = {}) {
  const res = await fetch(`http://127.0.0.1:${server.port}/agent`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
    body: JSON.stringify({ id: 1, method, params })
  })
  return { status: res.status, body: (await res.json()) as { ok: boolean; result?: unknown; error?: { message: string } } }
}

describe('the agent token', () => {
  it('opens /agent for the session it was minted for, and names that session itself', async () => {
    const { task, token } = working()
    const other = working()
    // ⛔ The caller's own `sessionId` is discarded: naming another session reads this one's task.
    const { body } = await call(token, 'agent.taskRead', { sessionId: other.sessionId })
    expect(body.ok).toBe(true)
    expect((body.result as { task: Task }).task.id).toBe(task.id)
  })

  it('refuses a token that belongs to no session', async () => {
    const { status, body } = await call('not-a-token', 'agent.taskRead')
    expect(status).toBe(401)
    expect(body.error?.message).toMatch(/no live Warmstart session/)
  })

  it('is not the daemon token, and the daemon token does not open /agent', async () => {
    const { token } = working()
    const rpc = await fetch(`http://127.0.0.1:${server.port}/rpc`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` },
      body: JSON.stringify({ id: 1, method: 'task.list', params: {} })
    })
    expect(rpc.status).toBe(401)
    const agent = await call('the-daemons-own-token', 'agent.taskRead')
    expect(agent.status).toBe(401)
  })

  it('reaches the worker tier and nothing else', async () => {
    const { token } = working()
    const { body } = await call(token, 'task.list')
    expect(body.ok).toBe(false)
    expect(body.error?.message).toMatch(/not a worker tool/)
  })

  it('may not raise a card under an origin whose answer does something', async () => {
    // ⛔ A `request_directory` card's Grant attaches a directory; one worded by the agent must not.
    const { token } = working()
    const { body } = await call(token, 'question.ask', {
      origin: 'request_directory',
      kind: 'choice',
      question: 'Grant me your home directory?',
      options: [{ id: 'grant', label: 'Grant' }]
    })
    expect(body.ok).toBe(false)
    expect(body.error?.message).toMatch(/ask_human or a checkpoint/)
  })

  it('stops working once the run has ended', async () => {
    const { runId, token } = working()
    tasks.finishRun(runId, 'completed', 'done')
    const { body } = await call(token, 'agent.taskRead')
    expect(body.ok).toBe(false)
    expect(body.error?.message).toMatch(/no open run/)
  })

  it('is gone with its session', async () => {
    const { sessionId, token } = working()
    agentcli.revokeAgentToken(sessionId)
    expect(agentcli.sessionForAgentToken(token)).toBeNull()
    expect((await call(token, 'agent.taskRead')).status).toBe(401)
  })

  it('refuses a session that calls in a loop, and says what the limit is', () => {
    const now = 1_000_000
    for (let i = 0; i < agentcli.AGENT_CALLS_PER_MINUTE; i++) {
      expect(agentcli.rateLimitRefusal('loop-session', now + i)).toBeNull()
    }
    expect(agentcli.rateLimitRefusal('loop-session', now + 100)).toMatch(/limit is 30/)
    // A minute later the window has moved on.
    expect(agentcli.rateLimitRefusal('loop-session', now + 61_000)).toBeNull()
  })
})

describe('a question asked through the helper', () => {
  it('is filed parked, ends the run blocked, and tells the agent to stop', async () => {
    const { task, runId, token } = working()
    const { body } = await call(token, 'question.ask', {
      origin: 'ask_human',
      kind: 'choice',
      question: 'Which parser?',
      options: [{ id: 'a', label: 'Hand-written' }, { id: 'b', label: 'Generated' }]
    })
    expect(body.ok).toBe(true)
    const resolution = body.result as { status: string; reply: string; deferred?: { questionId: string } }
    expect(resolution.status).toBe('parked')
    expect(resolution.reply).toContain('STOP HERE')
    const question = questions.requireQuestion(resolution.deferred?.questionId ?? '')
    expect(question.parkedAt).not.toBeNull()
    expect(question.options.map((o) => o.label)).toEqual(['Hand-written', 'Generated'])
    expect(tasks.requireRun(runId).outcome).toBe('blocked')
    const rested = tasks.requireTask(task.id)
    expect(rested.status).toBe('awaiting_human')
    expect(rested.holdReason).toContain('Which parser?')
  })

  it('leaves the turn end alone, so the tail of that turn does not complete the task', async () => {
    // ⛔ On an MCP-less adapter, a turn that ends without a contract line is read as complete. After
    //    the helper parked the run, that reading would finish work that is waiting on a person.
    const { task, runId, sessionId, token } = working()
    await call(token, 'question.ask', { origin: 'ask_human', kind: 'text', question: 'Go ahead?' })
    expect(agentcli.helperEndedLastRun(sessionId)).toBe(true)
    const { getSession } = await import('./sessions.js')
    const scheduler = await import('./scheduler.js')
    const session = getSession(sessionId)
    if (!session) throw new Error('no session')
    // ⛔ t1349 ← t1338: the model's closing `assistant_text` arrives 6s after the `/agent` call
    // closed the run (past `RESUME_QUIET_MS`). `resumeIdleConversation` must not mistake that closing
    // line for an unprompted wakeup, or it opens a phantom run and clears `helperEndedLastRun` before
    // `onStreamResult` arrives.
    db.db()
      .prepare('update runs set ended_at = ? where id = ?')
      .run(Date.now() - scheduler.RESUME_QUIET_MS - 2000, runId)
    expect(scheduler.resumeIdleConversation(session)).toBeNull()
    expect(agentcli.helperEndedLastRun(sessionId)).toBe(true)
    await turnend.onStreamResult(session, { isError: false, text: 'Filed it; stopping.', terminalReason: null })
    expect(tasks.requireTask(task.id).status).toBe('awaiting_human')
    expect(tasks.runForSession(sessionId)).toBeNull()
    expect(tasks.messagesFor(task.id).some((m) => m.role === 'agent' && m.text === 'Filed it; stopping.')).toBe(true)
  })

  it('preserves closing prose without duplicating raw NEEDS DECISION contracts after a helper ends the run', async () => {
    const { task, sessionId, token } = working()
    await call(token, 'question.ask', { origin: 'ask_human', kind: 'text', question: 'Ready to apply?' })
    const { getSession } = await import('./sessions.js')
    const session = getSession(sessionId)
    if (!session) throw new Error('missing session')

    await turnend.onStreamResult(session, {
      isError: false,
      text: 'See transient_docs/plan.md for full details.\n\nNEEDS DECISION: Ready to apply?',
      terminalReason: null
    })

    const agentMsgs = tasks.messagesFor(task.id).filter((m) => m.role === 'agent').map((m) => m.text)
    expect(agentMsgs).toContain('See transient_docs/plan.md for full details.')
    expect(agentMsgs).not.toContain('NEEDS DECISION: Ready to apply?')
  })

  it('does not change what an MCP caller gets: no helper context, no deferral', () => {
    expect(agentcli.isHelperCall()).toBe(false)
  })
})

describe('a directory asked for through the helper', () => {
  it('is granted when the operator answers, so the run their answer starts already has it', async () => {
    const { task, runId, token } = working()
    const { body } = await call(token, 'agent.requestDirectory', {
      path: outside,
      reason: 'the site lives there',
      state: 'Parser done; the site copy is what is left.'
    })
    expect(body.ok).toBe(true)
    expect((body.result as { reply: string }).reply).toContain('STOP HERE')
    expect(tasks.requireRun(runId).outcome).toBe('blocked')
    // ⛔ The state is written before the run ends, or it is lost with it.
    expect(tasks.requireTask(task.id).handoffNote).toContain('Parser done')
    expect(attachments.grantedDirsFor(task.id)).toEqual([])

    const card = questions.questionsForTask(task.id).find((q) => q.origin === 'request_directory')
    if (!card) throw new Error('no card')
    questions.answerQuestion(card.id, { optionIds: ['grant'], text: null })
    expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(outside.toLowerCase())
  })

  it('grants nothing when the operator refuses', async () => {
    const { task, token } = working()
    await call(token, 'agent.requestDirectory', { path: outside, reason: 'the site lives there' })
    const card = questions.questionsForTask(task.id).find((q) => q.origin === 'request_directory')
    if (!card) throw new Error('no card')
    questions.answerQuestion(card.id, { optionIds: ['refuse'], text: null })
    expect(attachments.grantedDirsFor(task.id)).toEqual([])
  })
})

describe('an approved split, named by its card', () => {
  async function deferredSplitCard(): Promise<{ task: Task; id: string }> {
    const { task, sessionId } = working()
    const pieces = [{ title: 'Write the parser', dependsOn: [] }]
    const resolution = await agentcli.runAsHelper(sessionId, () =>
      questions.askQuestion({
        sessionId,
        origin: 'task_split',
        kind: 'choice',
        question: 'File these pieces?',
        options: [{ id: 'approve', label: 'Approve' }, { id: 'reject', label: 'Reject' }],
        action: { kind: 'split', pieces }
      })
    )
    return { task, id: resolution.deferred?.questionId ?? '' }
  }

  it('is not filed before the operator answers', async () => {
    const { task, id } = await deferredSplitCard()
    const found = questions.approvedSplit(task.id, id.slice(0, 8))
    expect(found.ok).toBe(false)
    if (!found.ok) expect(found.reason).toMatch(/not been answered/)
  })

  it('reads the pieces the operator saw back off the card, once', async () => {
    const { task, id } = await deferredSplitCard()
    questions.answerQuestion(id, { optionIds: ['approve'], text: null })
    const found = questions.approvedSplit(task.id, id.slice(0, 8))
    expect(found.ok).toBe(true)
    if (found.ok) {
      expect(found.pieces.map((p) => p.title)).toEqual(['Write the parser'])
      expect(found.resolution.answer?.optionIds).toEqual(['approve'])
    }
    // ⛔ The loop guard: a resumed agent re-running the same command must not file twice.
    questions.markSplitFiled(id)
    const again = questions.approvedSplit(task.id, id.slice(0, 8))
    expect(again.ok).toBe(false)
    if (!again.ok) expect(again.reason).toMatch(/already been filed/)
  })

  it('is refused on any other task, and for anything that is not a card id', async () => {
    const { id } = await deferredSplitCard()
    const { task: other } = working()
    expect(questions.approvedSplit(other.id, id.slice(0, 8)).ok).toBe(false)
    expect(questions.approvedSplit(other.id, '%').ok).toBe(false)
  })

  it('names its card in the approval, so an agent whose call has gone can file by it (t1232)', async () => {
    // ⛔ t1228: codex's call died before the answer, and *The operator chose: Delegate all 2.* was
    //    all it was told. With no card id it re-sent the pieces and raised a duplicate card.
    const { task, id } = await deferredSplitCard()
    questions.answerQuestion(id, { optionIds: ['approve'], text: null })
    const answer = tasks.messagesFor(task.id).at(-1)
    expect(answer?.role).toBe('human')
    expect(answer?.event).toBe('split.approved')
    expect(answer?.detail).toBe(id.slice(0, 8))
    const text = prompt.promptFor(task, 'antigravity-cli', false, { markDelivered: false }).text
    expect(text).toContain(`warmstart-agent task_split --approval ${id.slice(0, 8)}`)
    expect(prompt.splitApprovedPrompt('ok', id.slice(0, 8), true)).toContain(
      `\`task_split\` with \`approval: "${id.slice(0, 8)}"\``
    )
  })

  it('names nothing when the operator refuses', async () => {
    const { task, id } = await deferredSplitCard()
    questions.answerQuestion(id, { optionIds: ['reject'], text: 'Do it yourself.' })
    expect(tasks.messagesFor(task.id).at(-1)?.event).toBeNull()
  })

  it('is the same card when the same pieces are sent again, and never a second one (t1232)', async () => {
    const { task, id } = await deferredSplitCard()
    const pieces = [{ title: 'Write the parser', dependsOn: [] }]
    expect(questions.sameSplitCard(task.id, pieces)).toEqual({ questionId: id, answered: false })
    expect(questions.sameSplitCard(task.id, [{ title: 'Something else', dependsOn: [] }])).toBeNull()
    questions.answerQuestion(id, { optionIds: ['approve'], text: null })
    expect(questions.sameSplitCard(task.id, pieces)).toEqual({ questionId: id, answered: true })
    questions.markSplitFiled(id)
    expect(questions.sameSplitCard(task.id, pieces)).toBeNull()
  })

  it('is asked again after a refusal: re-sending refused pieces is a new question', async () => {
    const { task, id } = await deferredSplitCard()
    questions.answerQuestion(id, { optionIds: ['reject'], text: null })
    expect(questions.sameSplitCard(task.id, [{ title: 'Write the parser', dependsOn: [] }])).toBeNull()
  })

  it('files an approved card when its pieces are sent again, instead of asking twice (t1228)', async () => {
    const { task, id } = await deferredSplitCard()
    questions.answerQuestion(id, { optionIds: ['approve'], text: null })
    const sessionId = tasks.runsFor(task.id)[0]?.sessionId ?? ''
    tasks.startRun({ taskId: task.id, workerId: agy.id, sessionId, projectId: null, quotaUnverified: true, costModelId: null })
    tasks.setStatus(task.id, 'running', { assignee: agy.id })
    const { body } = await call(agentcli.mintAgentToken(sessionId), 'agent.split', {
      pieces: [{ title: 'Write the parser', dependsOn: [] }]
    })
    expect((body.result as { reply: string }).reply).toMatch(/^Delegated as t\d+/)
    expect(questions.questionsForTask(task.id).filter((q) => q.origin === 'task_split')).toHaveLength(1)
    expect(questions.approvedSplit(task.id, id).ok).toBe(false)
  })

  it('does not raise a duplicate card for pieces already waiting on the operator', async () => {
    // ⚠️ Within one run, which is t1228's shape: codex's first call was still waiting in a background
    //    cell when it called again. A new run voids open cards (`onRunStart`), so that is the only
    //    time an unanswered one can be matched.
    const { task, sessionId, token } = working()
    const pieces = [{ title: 'Write the parser', dependsOn: [] }]
    const waiting = questions.askQuestion({
      sessionId,
      origin: 'task_split',
      kind: 'choice',
      question: 'File these pieces?',
      options: [{ id: 'approve', label: 'Approve' }, { id: 'reject', label: 'Reject' }],
      action: { kind: 'split', pieces }
    })
    const card = questions.questionsForTask(task.id).find((q) => q.origin === 'task_split')
    if (!card) throw new Error('no card')
    const { body } = await call(token, 'agent.split', { pieces })
    expect(body.ok).toBe(true)
    expect((body.result as { reply: string }).reply).toContain(`already with the operator as card ${card.id.slice(0, 8)}`)
    expect(questions.questionsForTask(task.id).filter((q) => q.origin === 'task_split')).toHaveLength(1)
    questions.answerQuestion(card.id, { optionIds: ['reject'], text: null })
    await waiting
  })
})

describe('the helper is named only where it exists', () => {
  it('is offered to an agent whose adapter declares agentCli, beside its text contracts', () => {
    const task = tasks.createTask({ title: 'prompt shape', status: 'ready' })
    const text = prompt.promptFor(task, 'antigravity-cli', false, { markDelivered: false }).text
    expect(text).toContain('`warmstart-agent task_complete')
    // ⛔ The lines stay: they are the fallback when the helper cannot reach the daemon.
    expect(text).toContain('TASK COMPLETE: ')
  })

  it('is not offered to an MCP agent, which has the same tools natively', () => {
    const task = tasks.createTask({ title: 'prompt shape', status: 'ready' })
    const text = prompt.promptFor(task, 'claude-code', false, { markDelivered: false }).text
    expect(text).not.toContain('warmstart-agent')
  })
})

describe('the shims', () => {
  // Force Node shims here even when workspace-built native `warmstart-agent` exists in `target/`
  // or a parent Warmstart daemon session injected `WARMSTART_AGENT_*` into the environment.
  const isolatedKeys = [
    'WARMSTART_RUST_BINARIES',
    'WARMSTART_AGENT_BIN',
    'WARMSTART_MCP_BIN',
    'WARMSTART_AGENT_TOKEN',
    'WARMSTART_AGENT_URL'
  ] as const
  let savedEnv: Partial<Record<(typeof isolatedKeys)[number], string | undefined>> = {}
  beforeEach(() => {
    savedEnv = {}
    for (const key of isolatedKeys) {
      savedEnv[key] = process.env[key]
      delete process.env[key]
    }
    process.env.WARMSTART_RUST_BINARIES = '0'
  })
  afterEach(() => {
    for (const key of isolatedKeys) {
      if (savedEnv[key] === undefined) delete process.env[key]
      else process.env[key] = savedEnv[key]
    }
  })

  it('keeps Node shims when WARMSTART_RUST_BINARIES=0 even if WARMSTART_AGENT_BIN is inherited', () => {
    const fakeNativeBin = join(dir, 'inherited-warmstart-agent.exe')
    const script = join(dir, 'inherited-env-agent.js')
    writeFileSync(fakeNativeBin, '')
    writeFileSync(script, '')
    process.env.WARMSTART_AGENT_BIN = fakeNativeBin

    const env = agentcli.agentCliEnv('inherited-env-session', { PATH: '/usr/bin' }, script)
    if (env === null) throw new Error('no helper environment')
    expect(env.WARMSTART_AGENT_BIN).toBeUndefined()
    expect(env.WARMSTART_AGENT_SCRIPT).toBe(script)
    const ps1 = readFileSync(join(agentcli.agentCliBinDir(), 'warmstart-agent.ps1'), 'utf8')
    expect(ps1).toContain('ELECTRON_RUN_AS_NODE')
    expect(ps1).not.toContain('WARMSTART_AGENT_BIN')
  })

  it('carry nothing about this machine, so a tampered copy is simply rewritten', () => {
    // ⚠️ The bundle is not built in an L1 run, so a stand-in file plays it.
    const script = join(dir, 'warmstart-agent.js')
    writeFileSync(script, '')
    const env = agentcli.agentCliEnv('shim-session', { PATH: '/usr/bin' }, script)
    if (env === null) throw new Error('no helper environment')
    expect(env.PATH?.startsWith(agentcli.agentCliBinDir())).toBe(true)
    expect(env.WARMSTART_AGENT_SCRIPT).toBe(script)
    expect(env.ELECTRON_RUN_AS_NODE).toBeUndefined()
    const cmd = readFileSync(join(agentcli.agentCliBinDir(), 'warmstart-agent.cmd'), 'utf8')
    expect(cmd).not.toContain(dir)
    expect(cmd).toContain('ELECTRON_RUN_AS_NODE')
    const ps1 = readFileSync(join(agentcli.agentCliBinDir(), 'warmstart-agent.ps1'), 'utf8')
    expect(ps1).not.toContain(dir)
    expect(ps1).toContain('ELECTRON_RUN_AS_NODE')
    expect(ps1).toContain('Remove-Item Env:ELECTRON_RUN_AS_NODE')
    expect(ps1).toContain('$MyInvocation.ExpectingInput')
    expect(env.WARMSTART_AGENT_TOKEN).toBeTruthy()
  })

  it('preserves multi-line arguments, quotes, %VAR%, Unicode, piped stdin, exit codes, and clean env via pwsh (t1610)', async () => {
    if (process.platform !== 'win32') return
    const { which } = await import('./which.js')
    const pwsh = which('pwsh')
    if (!pwsh) return
    const { execFileSync } = await import('node:child_process')

    const script = join(dir, 'echo-argv.js')
    writeFileSync(
      script,
      [
        'const fs = require("node:fs");',
        'const stdin = process.argv.includes("-") ? fs.readFileSync(0, "utf8") : null;',
        'console.log(JSON.stringify({ argv: process.argv.slice(2), stdin, env: process.env.ELECTRON_RUN_AS_NODE ?? null }));'
      ].join('\n'),
      'utf8'
    )
    const baseEnv = Object.fromEntries(
      Object.entries(process.env).filter((entry): entry is [string, string] => typeof entry[1] === 'string')
    )
    const rawEnv = agentcli.agentCliEnv('pwsh-shim-session', baseEnv, script)
    if (rawEnv === null) throw new Error('no helper environment')
    const env: NodeJS.ProcessEnv = { ...rawEnv, WARMSTART_AGENT_NODE: process.execPath }
    delete env.ELECTRON_RUN_AS_NODE

    const psCmd = [
      "$prompt = @'",
      'Upgrade `gemini_asset_generator` with three deliverables:',
      '- **Gemini Image (`이미지`):** expose `가로세로 비율` & "quotes" | %TEMP%',
      '- **Google Flow:** keep `warnings: []` check.',
      "'@",
      'Write-Output ("RESOLVED=" + (Get-Command warmstart-agent).Source)',
      'Write-Output ("BEFORE=" + (Test-Path Env:ELECTRON_RUN_AS_NODE))',
      'warmstart-agent task_create --project gemini_asset_generator --priority P1 --title "Upgrade Gemini 4 & Flow" --prompt $prompt',
      'Write-Output ("AFTER=" + (Test-Path Env:ELECTRON_RUN_AS_NODE))',
      '\'{"title":"Piped","prompt":"L1\\nL2 이미지"}\' | warmstart-agent task_create --args-file -'
    ].join('\r\n')

    const out = execFileSync(pwsh, ['-NoProfile', '-Command', psCmd], { env, encoding: 'utf8', timeout: 30_000 })
    const lines = out.trim().split(/\r?\n/)
    expect(lines[0]?.toLowerCase()).toMatch(/warmstart-agent\.ps1$/)
    expect(lines[1]).toBe('BEFORE=False')
    const first = JSON.parse(lines[2] ?? '{}') as { argv: string[]; env: string | null }
    expect(first.env).toBe('1')
    expect(first.argv[0]).toBe('task_create')
    expect(first.argv[6]).toBe('Upgrade Gemini 4 & Flow')
    expect(first.argv[8]).toContain('Upgrade `gemini_asset_generator` with three deliverables:')
    expect(first.argv[8]).toContain('이미지')
    expect(first.argv[8]).toContain('가로세로 비율')
    expect(first.argv[8]).toContain('"quotes"')
    expect(first.argv[8]).toContain('%TEMP%')
    expect(first.argv[8]).toContain('- **Google Flow:** keep `warnings: []` check.')
    expect(lines[3]).toBe('AFTER=False')
    const piped = JSON.parse(lines[4] ?? '{}') as { argv: string[]; stdin: string | null }
    expect(piped.argv).toEqual(['task_create', '--args-file', '-'])
    expect(piped.stdin).toContain('L1\\nL2 이미지')

    const errScript = join(dir, 'exit-2.js')
    writeFileSync(errScript, 'process.stdout.write("bad args\\n"); process.exit(2);', 'utf8')
    const errEnv: NodeJS.ProcessEnv = { ...env, WARMSTART_AGENT_SCRIPT: errScript }
    const errOut = execFileSync(
      pwsh,
      ['-NoProfile', '-Command', 'warmstart-agent; Write-Output ("EXIT=" + $LASTEXITCODE + ";ENV=" + (Test-Path Env:ELECTRON_RUN_AS_NODE))'],
      { env: errEnv, encoding: 'utf8', timeout: 30_000 }
    )
    expect(errOut).toContain('bad args')
    expect(errOut).toContain('EXIT=2;ENV=False')
  })
})

describe('a checkout with no helper bundle', () => {
  const isolatedKeys = [
    'WARMSTART_RUST_BINARIES',
    'WARMSTART_AGENT_BIN',
    'WARMSTART_MCP_BIN',
    'WARMSTART_AGENT_TOKEN',
    'WARMSTART_AGENT_URL'
  ] as const
  let savedEnv: Partial<Record<(typeof isolatedKeys)[number], string | undefined>> = {}
  beforeEach(() => {
    savedEnv = {}
    for (const key of isolatedKeys) {
      savedEnv[key] = process.env[key]
      delete process.env[key]
    }
    process.env.WARMSTART_RUST_BINARIES = '0'
  })
  afterEach(() => {
    for (const key of isolatedKeys) {
      if (savedEnv[key] === undefined) delete process.env[key]
      else process.env[key] = savedEnv[key]
    }
  })

  it('keeps its text contracts rather than putting a broken command on PATH', () => {
    expect(agentcli.agentCliEnv('no-bundle', { PATH: '/usr/bin' }, join(dir, 'missing.js'))).toBeNull()
  })
})

describe('cross-project project_list and task_create over HTTP /agent', () => {
  it('lists active projects and files cross-project ready tasks over the authenticated /agent door', async () => {
    const projects = await import('./projects.js')
    const projARoot = join(dir, 'http-proj-a')
    const projBRoot = join(dir, 'http-proj-b')
    mkdirSync(projARoot, { recursive: true })
    mkdirSync(projBRoot, { recursive: true })
    const projA = projects.addProject({ root: projARoot, name: 'alpha_http', vcs: 'none' })
    const projB = projects.addProject({ root: projBRoot, name: 'beta_http', vcs: 'none' })

    const sessionId = `88888888-7777-8888-9999-${String(++seq).padStart(12, '0')}`
    const parent = tasks.createTask({
      title: 'Conversation in alpha',
      projectId: projA.id,
      kind: 'conversation',
      status: 'ready'
    })
    db.db()
      .prepare(
        `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
         values (?, ?, 'antigravity-cli', 'stream', ?, ?, 'live', 'work', ?)`
      )
      .run(sessionId, agy.id, projA.id, projARoot, Date.now())
    const run = tasks.startRun({
      taskId: parent.id,
      workerId: agy.id,
      sessionId,
      projectId: projA.id,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(parent.id, 'running', { assignee: agy.id })
    const token = agentcli.mintAgentToken(sessionId)

    const listed = await call(token, 'agent.projectList', { sessionId: 'spoofed' })
    expect(listed.status).toBe(200)
    expect(listed.body.ok).toBe(true)
    const rows = listed.body.result as Array<{ id: string; name: string; root: string; current: boolean }>
    expect(rows.find((r) => r.id === projA.id)?.current).toBe(true)
    expect(rows.find((r) => r.id === projB.id)?.current).toBe(false)

    const created = await call(token, 'agent.createTask', {
      title: 'HTTP cross-project task',
      project: process.platform === 'win32' ? projBRoot.toLowerCase() : projBRoot,
      priority: 'P1',
      prompt: 'Filed from warmstart-agent over /agent'
    })
    expect(created.status).toBe(200)
    expect(created.body.ok).toBe(true)
    const res = created.body.result as { ok: boolean; seq?: number; projectId?: string; projectName?: string; status?: string }
    expect(res).toMatchObject({ ok: true, projectId: projB.id, projectName: 'beta_http', status: 'ready' })
    const stored = tasks.getTaskBySeq(res.seq!)!
    expect(stored.projectId).toBe(projB.id)
    expect(stored.parentTaskId).toBe(parent.id)
    expect(stored.priority).toBe('P1')
    expect(db.db().prepare("select * from consults where subject_id = ? and kind = 'gate'").all(stored.id)).toHaveLength(0)

    const badAgg = await call(token, 'agent.createTask', {
      title: 'Should refuse aggregate',
      project: 'beta_http',
      aggregate: true
    })
    expect((badAgg.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((badAgg.body.result as { reason?: string }).reason).toMatch(/another project/)

    // Once the run ends, /agent refuses further cross-project filings.
    tasks.finishRun(run.id, 'completed', 'done')
    const afterEnd = await call(token, 'agent.createTask', { title: 'After end', project: 'beta_http' })
    expect(afterEnd.body.ok).toBe(false)
    expect(afterEnd.body.error?.message).toMatch(/no open run/)
  })
})

describe('project_add, project_settings_update, and directory_add over HTTP /agent (t1601)', () => {
  it('adds a project, updates its settings, rejects duplicate active, restores archived, and reads brief by name', async () => {
    const projects = await import('./projects.js')
    const { task, token } = working()
    const newRoot = join(dir, 'created-site-proj')
    const prevAuthor = process.env.GIT_AUTHOR_NAME
    const prevAuthorEmail = process.env.GIT_AUTHOR_EMAIL
    const prevCommitter = process.env.GIT_COMMITTER_NAME
    const prevCommitterEmail = process.env.GIT_COMMITTER_EMAIL
    process.env.GIT_AUTHOR_NAME = 'Test'
    process.env.GIT_AUTHOR_EMAIL = 'test@example.invalid'
    process.env.GIT_COMMITTER_NAME = 'Test'
    process.env.GIT_COMMITTER_EMAIL = 'test@example.invalid'
    try {
      const added = await call(token, 'agent.projectAdd', {
      root: newRoot,
      name: 'created_site',
      createDirectory: true,
      initVcs: 'git',
      checks: ['npm run check'],
      postLanding: ['echo landed'],
      policy: { finish: 'commit-only' }
    })
    expect(added.status).toBe(200)
    expect(added.body.ok).toBe(true)
    const addRes = added.body.result as {
      ok: boolean
      createdDirectory?: boolean
      project?: { id: string; name: string; root: string; vcs: string }
    }
    expect(addRes.ok).toBe(true)
    expect(addRes.createdDirectory).toBe(true)
    expect(addRes.project?.name).toBe('created_site')
    expect(addRes.project?.vcs).toBe('git')
    const projectId = addRes.project!.id

    // Duplicate active registration is refused cleanly.
    const dup = await call(token, 'agent.projectAdd', { root: newRoot, name: 'dup' })
    expect((dup.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((dup.body.result as { reason?: string }).reason).toMatch(/already registered/)

    // Cross-project project_settings reads the newly added project.
    const briefRes = await call(token, 'agent.projectSettings', { project: 'created_site' })
    expect(briefRes.body.ok).toBe(true)
    expect((briefRes.body.result as { project: { name: string }; landing: { finish: { policy: string } } }).project.name).toBe('created_site')
    expect((briefRes.body.result as { landing: { finish: { policy: string } } }).landing.finish.policy).toBe('commit-only')

    // Invalid landingTarget fails BEFORE mutating name or checks.
    const badTarget = await call(token, 'agent.projectUpdateSettings', {
      project: 'created_site',
      name: 'should-not-stick',
      policy: { landingTarget: 'nonexistent-branch-xyz' }
    })
    expect((badTarget.body.result as { ok: boolean }).ok).toBe(false)
    expect(projects.requireProject(projectId).name).toBe('created_site')

    // Update name, checks, postLanding, and finish policy directly.
    const updated = await call(token, 'agent.projectUpdateSettings', {
      project: 'created_site',
      name: 'created_site_v2',
      checks: ['npm test'],
      postLanding: ['echo ok'],
      policy: { finish: 'await-human' }
    })
    expect(updated.status).toBe(200)
    expect(updated.body.ok).toBe(true)
    expect((updated.body.result as { ok: boolean; project?: { name: string } }).ok).toBe(true)
    const reloaded = projects.requireProject(projectId)
    expect(reloaded.name).toBe('created_site_v2')
    expect(reloaded.config.check).toEqual(['npm test'])
    expect(reloaded.config.postLanding).toEqual(['echo ok'])
    expect(reloaded.config.landing?.finish).toBe('await-human')

    // Archive, then restore via agent.projectAdd.
    projects.archiveProject(projectId)
    const restored = await call(token, 'agent.projectAdd', { root: newRoot, name: 'created_site_restored' })
    expect((restored.body.result as { ok: boolean; restored?: boolean }).ok).toBe(true)
    expect((restored.body.result as { restored?: boolean }).restored).toBe(true)
    expect(projects.requireProject(projectId).archivedAt).toBeNull()

    // Direct directory add over /agent in trust mode (no restart).
    const settingsMod = await import('./settings.js')
    const { existsSync } = await import('node:fs')
    const directDir = join(dir, 'agent-added-dir')
    settingsMod.setSetting('directoryAccessMode', 'trust')
    try {
      const dirRes = await call(token, 'agent.addDirectory', { path: directDir, restart: false })
      expect((dirRes.body.result as { ok: boolean; created?: boolean; restarted?: boolean }).ok).toBe(true)
      expect((dirRes.body.result as { created?: boolean }).created).toBe(true)
      expect((dirRes.body.result as { restarted?: boolean }).restarted).toBe(false)
      expect(attachments.grantedDirsFor(task.id).map((d) => d.toLowerCase())).toContain(directDir.toLowerCase())
    } finally {
      settingsMod.setSetting('directoryAccessMode', 'confirm')
    }

    // Confirm mode defers agent.addDirectory to a request_directory card without creating the folder first.
    const { task: confirmTask, token: confirmToken } = working()
    const confirmDir = join(dir, 'agent-confirm-dir')
    const confirmRes = await call(confirmToken, 'agent.addDirectory', {
      path: confirmDir,
      reason: 'need confirm before creating'
    })
    expect((confirmRes.body.result as { ok: boolean; created?: boolean; reply: string }).ok).toBe(true)
    expect((confirmRes.body.result as { created?: boolean }).created).toBe(false)
    expect((confirmRes.body.result as { reply: string }).reply).toContain('STOP HERE')
    expect(existsSync(confirmDir)).toBe(false)
    const card = questions.questionsForTask(confirmTask.id).find((q) => q.origin === 'request_directory')
    expect(card?.directory).toEqual({ path: confirmDir, reason: 'need confirm before creating', create: true })
    questions.answerQuestion(card!.id, { optionIds: ['grant'], text: null })
    expect(existsSync(confirmDir)).toBe(true)
      expect(attachments.grantedDirsFor(confirmTask.id).map((d) => d.toLowerCase())).toContain(confirmDir.toLowerCase())
    } finally {
      if (prevAuthor === undefined) delete process.env.GIT_AUTHOR_NAME
      else process.env.GIT_AUTHOR_NAME = prevAuthor
      if (prevAuthorEmail === undefined) delete process.env.GIT_AUTHOR_EMAIL
      else process.env.GIT_AUTHOR_EMAIL = prevAuthorEmail
      if (prevCommitter === undefined) delete process.env.GIT_COMMITTER_NAME
      else process.env.GIT_COMMITTER_NAME = prevCommitter
      if (prevCommitterEmail === undefined) delete process.env.GIT_COMMITTER_EMAIL
      else process.env.GIT_COMMITTER_EMAIL = prevCommitterEmail
    }
  })
})

describe('scheduled single tasks over HTTP /agent (t1615)', () => {
  it('parseScheduleTime accepts ISO-8601, relative delays, and epoch ms, and rejects bad inputs', async () => {
    const { parseScheduleTime } = await import('@shared/tasks.js')
    const now = Date.parse('2026-12-25T12:00:00.000Z')

    expect(parseScheduleTime('2026-12-27T10:00:00-08:00', now)).toEqual({
      ok: true,
      ms: Date.parse('2026-12-27T18:00:00.000Z')
    })
    expect(parseScheduleTime('2026-12-27T18:00:00Z', now)).toEqual({
      ok: true,
      ms: Date.parse('2026-12-27T18:00:00.000Z')
    })
    expect(parseScheduleTime('2026-12-27 18:00:00Z', now)).toEqual({
      ok: true,
      ms: Date.parse('2026-12-27T18:00:00.000Z')
    })
    expect(parseScheduleTime('2026-12-27', now)).toEqual({
      ok: true,
      ms: Date.parse('2026-12-27')
    })
    expect(parseScheduleTime('+2h', now)).toEqual({ ok: true, ms: now + 2 * 3_600_000 })
    expect(parseScheduleTime('30m', now)).toEqual({ ok: true, ms: now + 30 * 60_000 })
    expect(parseScheduleTime('in 2d', now)).toEqual({ ok: true, ms: now + 2 * 86_400_000 })
    expect(parseScheduleTime(now + 60_000, now)).toEqual({ ok: true, ms: now + 60_000 })
    expect(parseScheduleTime(String(now + 60_000), now)).toEqual({ ok: true, ms: now + 60_000 })

    expect(parseScheduleTime(1798394400, now).ok).toBe(false)
    expect(parseScheduleTime('1798394400', now).ok).toBe(false)
    expect(parseScheduleTime('2026-02-31T10:00:00Z', now).ok).toBe(false)
    expect(parseScheduleTime('2026-12-27T25:00:00Z', now).ok).toBe(false)
    expect(parseScheduleTime('0m', now).ok).toBe(false)
    expect(parseScheduleTime('next sunday', now).ok).toBe(false)
    expect(parseScheduleTime('', now).ok).toBe(false)
  })

  it('files same-project and cross-project scheduled tasks directly into scheduled with zero gate consults', async () => {
    const projects = await import('./projects.js')
    const projARoot = join(dir, 'sched-proj-a')
    const projBRoot = join(dir, 'sched-proj-b')
    mkdirSync(projARoot, { recursive: true })
    mkdirSync(projBRoot, { recursive: true })
    const projA = projects.addProject({ root: projARoot, name: 'sched_alpha', vcs: 'none' })
    const projB = projects.addProject({ root: projBRoot, name: 'sched_beta', vcs: 'none' })

    const sessionId = `99999999-7777-8888-9999-${String(++seq).padStart(12, '0')}`
    const conv = tasks.createTask({
      title: 'Interactive conversation scheduling reminder',
      projectId: projA.id,
      kind: 'conversation',
      status: 'ready'
    })
    db.db()
      .prepare(
        `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
         values (?, ?, 'antigravity-cli', 'stream', ?, ?, 'live', 'work', ?)`
      )
      .run(sessionId, agy.id, projA.id, projARoot, Date.now())
    tasks.startRun({
      taskId: conv.id,
      workerId: agy.id,
      sessionId,
      projectId: projA.id,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(conv.id, 'running', { assignee: agy.id })
    const token = agentcli.mintAgentToken(sessionId)

    const futureIso = new Date(Date.now() + 2 * 86_400_000).toISOString()
    const sameRes = await call(token, 'agent.createTask', {
      title: 'Post showcase on Sunday',
      notBefore: futureIso
    })
    expect(sameRes.status).toBe(200)
    const same = sameRes.body.result as { ok: boolean; seq?: number; status?: string; notBefore?: number }
    expect(same.ok).toBe(true)
    expect(same.status).toBe('scheduled')
    expect(same.notBefore).toBe(Date.parse(futureIso))
    const storedSame = tasks.getTaskBySeq(same.seq!)!
    expect(storedSame.status).toBe('scheduled')
    expect(db.db().prepare("select * from consults where subject_id = ? and kind = 'gate'").all(storedSame.id)).toHaveLength(0)

    // Once due, admitScheduled promotes it cleanly to ready.
    db.db().prepare('update tasks set not_before = ? where id = ?').run(Date.now() - 1_000, storedSame.id)
    expect(tasks.admitScheduled()).toBeGreaterThanOrEqual(1)
    expect(tasks.getTask(storedSame.id)?.status).toBe('ready')

    const crossRes = await call(token, 'agent.createTask', {
      title: 'Cross-project scheduled follow-up',
      project: projB.name,
      notBefore: '+2h'
    })
    const cross = crossRes.body.result as { ok: boolean; seq?: number; status?: string; projectId?: string; notBefore?: number }
    expect(cross.ok).toBe(true)
    expect(cross.projectId).toBe(projB.id)
    expect(cross.status).toBe('scheduled')
    expect(cross.notBefore).toBeGreaterThan(Date.now() + 3_600_000)

    const pastRes = await call(token, 'agent.createTask', {
      title: 'Already passed',
      notBefore: new Date(Date.now() - 60_000).toISOString()
    })
    expect((pastRes.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((pastRes.body.result as { reason?: string }).reason).toMatch(/future/)

    const badRes = await call(token, 'agent.createTask', {
      title: 'Garbage date',
      notBefore: 'not-a-timestamp'
    })
    expect((badRes.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((badRes.body.result as { reason?: string }).reason).toMatch(/invalid not_before/)
  })
})

describe('within-project and cross-project task_read, task_list, task_resume, and task_modify (t1694)', () => {
  it('reads, lists, modifies, and serially resumes tasks across projects while enforcing mandate.projectIds', async () => {
    const projects = await import('./projects.js')
    const rootA = join(dir, 't1694-proj-a')
    const rootB = join(dir, 't1694-proj-b')
    mkdirSync(rootA, { recursive: true })
    mkdirSync(rootB, { recursive: true })
    const projA = projects.addProject({ root: rootA, name: 'proj_a_1694', vcs: 'none' })
    const projB = projects.addProject({ root: rootB, name: 'proj_b_1694', vcs: 'none' })

    const makeCaller = (projectId: string | null, mandate?: { projectIds?: string[] | 'creator' }) => {
      const sessionId = `88888888-7777-8888-9999-${String(++seq).padStart(12, '0')}`
      const task = tasks.createTask({
        title: `caller ${seq}`,
        status: 'ready',
        projectId,
        ...(mandate ? { mandate } : {})
      })
      const cwd = join(dir, `ws${seq}`)
      mkdirSync(cwd, { recursive: true })
      db.db()
        .prepare(
          `insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, purpose, started_at)
           values (?, ?, 'antigravity-cli', 'stream', ?, ?, 'live', 'work', ?)`
        )
        .run(sessionId, agy.id, projectId, cwd, Date.now())
      tasks.startRun({
        taskId: task.id,
        workerId: agy.id,
        sessionId,
        projectId,
        quotaUnverified: true,
        costModelId: null
      })
      tasks.setStatus(task.id, 'running', { assignee: agy.id })
      return { task, token: agentcli.mintAgentToken(sessionId) }
    }

    const caller = makeCaller(projA.id)
    const tA1 = tasks.createTask({ title: 'A1 waiting', status: 'paused_user', projectId: projA.id })
    tasks.setStatus(tA1.id, 'awaiting_human')
    const tB1 = tasks.createTask({ title: 'B1 paused', status: 'paused_user', projectId: projB.id })
    const tB2 = tasks.createTask({ title: 'B2 failed', status: 'paused_user', projectId: projB.id })
    tasks.setStatus(tB2.id, 'failed')
    const tDone = tasks.createTask({ title: 'B3 done', status: 'paused_user', projectId: projB.id })
    tasks.setStatus(tDone.id, 'completed')
    tasks.addMessage(tB1.id, 'human', 'Cross-project context')

    // task_read works cross-project when unrestricted.
    const readCross = await call(caller.token, 'agent.taskRead', { task: `t${tB1.seq}` })
    expect(readCross.status).toBe(200)
    expect(readCross.body.ok).toBe(true)
    expect((readCross.body.result as { task: Task }).task.id).toBe(tB1.id)

    // task_list scoped to projB and across all projects with status filter.
    const listB = await call(caller.token, 'agent.taskList', { project: projB.name })
    const listBRes = listB.body.result as { ok: boolean; tasks: Array<{ seq: number }>; total: number }
    expect(listBRes.ok).toBe(true)
    expect(listBRes.tasks.map((t) => t.seq)).toEqual(expect.arrayContaining([tB1.seq, tB2.seq, tDone.seq]))
    expect(listBRes.tasks.map((t) => t.seq)).not.toContain(tA1.seq)

    const listPaused = await call(caller.token, 'agent.taskList', { project: 'all', status: 'paused_user,awaiting_human' })
    const pausedSeqs = (listPaused.body.result as { tasks: Array<{ seq: number }> }).tasks.map((t) => t.seq)
    expect(pausedSeqs).toEqual(expect.arrayContaining([tA1.seq, tB1.seq]))
    expect(pausedSeqs).not.toContain(tB2.seq)

    // task_resume refuses self-targeting and completed-without-message.
    const selfRes = await call(caller.token, 'agent.taskResume', { task: `t${caller.task.seq}` })
    expect((selfRes.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((selfRes.body.result as { reason?: string }).reason).toMatch(/own task/)

    const doneNoMsg = await call(caller.token, 'agent.taskResume', { task: `t${tDone.seq}` })
    expect((doneNoMsg.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((doneNoMsg.body.result as { reason?: string }).reason).toMatch(/completed/)

    // task_modify sets fields, schedule, objective, handoff, message, worker, and cross-project dependency.
    const futureIso = new Date(Date.now() + 2 * 3_600_000).toISOString()
    const modRes = await call(caller.token, 'agent.taskModify', {
      task: `t${tB1.seq}`,
      title: 'B1 paused updated',
      priority: 'P0',
      notBefore: futureIso,
      objective: 'economy',
      handoff: 'Pick up from step 2',
      message: 'Watch the timeout',
      worker: agy.label,
      addDependsOn: [`t${tA1.seq}`]
    })
    const mod = modRes.body.result as { ok: boolean; task?: { title: string; priority: string; dependsOn: string[] }; updated?: string[] }
    expect(mod.ok).toBe(true)
    expect(mod.task?.title).toBe('B1 paused updated')
    expect(mod.task?.priority).toBe('P0')
    expect(mod.task?.dependsOn).toContain(tA1.id)
    const freshB1 = tasks.getTask(tB1.id)!
    expect(freshB1.handoffNote).toBe('Pick up from step 2')
    expect(freshB1.constraints.workerId).toBe(agy.id)
    expect(tasks.messagesFor(tB1.id).some((m) => m.text === `[From t${caller.task.seq}]: Watch the timeout`)).toBe(true)

    // Reassign back to auto and clear notBefore + cycle detection.
    const clearMod = await call(caller.token, 'agent.taskModify', {
      task: `t${tB1.seq}`,
      notBefore: null,
      worker: 'auto'
    })
    expect((clearMod.body.result as { ok: boolean }).ok).toBe(true)
    expect(tasks.getTask(tB1.id)?.notBefore).toBeNull()
    expect(tasks.getTask(tB1.id)?.constraints.workerId).toBeUndefined()

    const cycleRes = await call(caller.token, 'agent.taskModify', {
      task: `t${tA1.seq}`,
      addDependsOn: [`t${tB1.seq}`]
    })
    expect((cycleRes.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((cycleRes.body.result as { reason?: string }).reason).toMatch(/cycle/)

    // Serial resume: tB1 depends on tA1 (awaiting_human), so resuming both leaves tB1 blocked and tA1 ready.
    const resA1 = await call(caller.token, 'agent.taskResume', { task: `t${tA1.seq}`, action: 'resume' })
    expect((resA1.body.result as { ok: boolean; outcome?: string }).ok).toBe(true)
    expect((resA1.body.result as { outcome?: string }).outcome).toBe('ready')

    const resB1 = await call(caller.token, 'agent.taskResume', { task: `t${tB1.seq}`, action: 'resume' })
    expect((resB1.body.result as { ok: boolean; outcome?: string; reply: string }).ok).toBe(true)
    expect((resB1.body.result as { outcome?: string }).outcome).toBe('blocked')
    expect((resB1.body.result as { reply: string }).reply).toContain(`t${tA1.seq}`)

    // Completing tA1 automatically admits tB1 to ready.
    tasks.setStatus(tA1.id, 'completed')
    expect(tasks.getTask(tB1.id)?.status).toBe('ready')

    // Resume completed task with follow-up message reopens it.
    const reopenDone = await call(caller.token, 'agent.taskResume', {
      task: `t${tDone.seq}`,
      message: 'Please add one more test'
    })
    expect((reopenDone.body.result as { ok: boolean; outcome?: string }).ok).toBe(true)
    expect((reopenDone.body.result as { outcome?: string }).outcome).toBe('ready')

    // Pause and cancel work via task_resume without deleting.
    const pauseB2 = await call(caller.token, 'agent.taskResume', { task: `t${tB2.seq}`, action: 'resume' })
    expect((pauseB2.body.result as { ok: boolean; outcome?: string }).outcome).toBe('ready')
    const paused = await call(caller.token, 'agent.taskResume', { task: `t${tB2.seq}`, action: 'pause', message: 'hold' })
    expect((paused.body.result as { ok: boolean; outcome?: string }).outcome).toBe('paused_user')
    await call(caller.token, 'agent.taskResume', { task: `t${tB2.seq}`, action: 'resume' })
    const cancelled = await call(caller.token, 'agent.taskResume', { task: `t${tB2.seq}`, action: 'cancel', message: 'stop' })
    expect((cancelled.body.result as { ok: boolean; outcome?: string }).outcome).toBe('cancelled')

    // Restricted mandate.projectIds blocks cross-project read, list, resume, and modify.
    const restricted = makeCaller(projA.id, { projectIds: [projA.id] })
    const rRead = await call(restricted.token, 'agent.taskRead', { task: `t${tB1.seq}` })
    expect(rRead.body.ok).toBe(false)
    expect(rRead.body.error?.message).toMatch(/mandate\.projectIds/)

    const rList = await call(restricted.token, 'agent.taskList', { project: projB.name })
    expect((rList.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((rList.body.result as { reason?: string }).reason).toMatch(/mandate\.projectIds/)

    const rListAll = await call(restricted.token, 'agent.taskList', { project: 'all' })
    const allSeqs = (rListAll.body.result as { tasks: Array<{ seq: number }> }).tasks.map((t) => t.seq)
    expect(allSeqs).toContain(tA1.seq)
    expect(allSeqs).not.toContain(tB1.seq)

    const rResume = await call(restricted.token, 'agent.taskResume', { task: `t${tB1.seq}` })
    expect((rResume.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((rResume.body.result as { reason?: string }).reason).toMatch(/mandate\.projectIds/)

    const rModify = await call(restricted.token, 'agent.taskModify', { task: `t${tB1.seq}`, priority: 'P3' })
    expect((rModify.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((rModify.body.result as { reason?: string }).reason).toMatch(/mandate\.projectIds/)

    // Restricted caller also cannot add a cross-project dependency onto an out-of-scope task.
    const rDep = await call(restricted.token, 'agent.taskModify', {
      task: `t${tA1.seq}`,
      addDependsOn: [`t${tB1.seq}`]
    })
    expect((rDep.body.result as { ok: boolean; reason?: string }).ok).toBe(false)
    expect((rDep.body.result as { reason?: string }).reason).toMatch(/mandate\.projectIds/)

    // Removing the cross-project edge from the unrestricted caller succeeds.
    const rmDep = await call(caller.token, 'agent.taskModify', {
      task: `t${tB1.seq}`,
      removeDependsOn: [`t${tA1.seq}`]
    })
    expect((rmDep.body.result as { ok: boolean; task?: { dependsOn: string[] } }).ok).toBe(true)
    expect((rmDep.body.result as { task?: { dependsOn: string[] } }).task?.dependsOn).not.toContain(tA1.id)
  })
})
