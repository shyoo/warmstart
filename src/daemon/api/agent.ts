/** The worker RPCs an agent reaches through MCP, and the only ones it can. */
import { existsSync } from 'node:fs'
import { isAbsolute } from 'node:path'
import {
  addMessage,
  admit,
  attachDependency,
  createTask,
  detachDependency,
  getTask,
  getTaskBySeq,
  listTasks,
  messagesFor,
  projectUsesGitBranches,
  requireTask,
  runForSession,
  runsFor,
  setHoldReason,
  setTaskHandoff,
  updateTask
} from '../tasks.js'
import { db } from '../db.js'
import { emit } from '../events.js'
import { listWorkers } from '../workers.js'
import { resolveFinishPolicy } from '../finish.js'
import { relandTask, resolveRetryOnTask } from '../resolutions.js'
import { applyTaskModel, applyTaskWorker, reassignForResolveRetry, setWorkspaceModeChecked } from './tasks.js'
import { canonicalPath, samePath } from '../fspath.js'
import { landConversationWork } from '../conversationland.js'
import { approvedSplit, askQuestion, markSplitFiled, sameSplitCard, voidQuestionsForTask } from '../questions.js'
import { AGENT_CLI_COMMAND } from '../agentcli.js'
import { addSplitDependency, applySplit, isDelegation, splitApprovalFor, validateSplit } from '../split.js'
import { delegationStatusFor, pendingDelegateRequest } from '../delegation.js'
import { buildSubtaskBrief, setSubtaskBriefAlarm } from '../subtaskbrief.js'
import { effectiveAutoModelTiers } from './workers.js'
import {
  becomeConversation,
  nextRound,
  recordVerdict,
  verdictFromAnswer,
  renderAgreement,
  seatsOf,
  validateAgreement
} from '../debate.js'
import { cancelTask } from '../cancel.js'
import { addProject, getProject, listProjects, renameProject, setProjectChecks, setProjectPostLanding } from '../projects.js'
import { createProject } from '../projectsetup.js'
import { branchNameFor, branchTitleFor, landingTargetRefusal } from '../worktrees.js'
import { addDirectory, requestDirectory } from '../dirgrants.js'
import { readProjectBrief } from '../projectbrief.js'
import { applyProjectPolicy } from './projects.js'
import { completeTask, continueTask, deliverToLiveSession, endPlannerForSplit, noteHandoffRecorded, nudgeScheduler, parkForHuman } from '../scheduler.js'
import {
  DEBATE_VERDICT_DETAILS,
  DEBATE_VERDICT_LABELS,
  DEBATE_VERDICTS,
  PRESETS,
  parseScheduleTime,
  resolveWorkspaceMode,
  trunkPolicyConflict,
  type Priority,
  type Project,
  type Task,
  type TaskStatus
} from '@shared/tasks.js'
import { verdictInstruction } from '../prompt.js'
import { errorMessage } from '@shared/errors.js'
import type { Api, ApiContext } from './support.js'
import { admitAgentTask } from './support.js'

type AgentMethod =
  | 'agent.taskRead' | 'agent.taskList' | 'agent.taskResume' | 'agent.taskModify'
  | 'agent.projectSettings' | 'agent.projectList' | 'agent.projectAdd' | 'agent.projectUpdateSettings'
  | 'agent.complete' | 'agent.awaitHuman' | 'agent.createTask' | 'agent.split' | 'agent.delegationStatus'
  | 'agent.subtaskBrief' | 'agent.subtaskBriefAlarm' | 'agent.depend'
  | 'agent.handoff' | 'agent.land' | 'agent.debateRound' | 'agent.requestDirectory' | 'agent.addDirectory'

/**
 * How many malformed `debate_round` calls a debate tolerates before it is handed to a person.
 *
 * ⛔ **The deterministic fallback, and it is written before the happy path for the reason
 * `AGENTS.md` gives: every judgment event needs one.** A validator that refuses forever is a run
 * that spends the operator's window arguing with a schema. Three is enough for a real mistake and
 * few enough that a prompt which is simply wrong stops costing money — and a reply that keeps
 * failing means the *prompt* is wrong, once an errored turn has been ruled out.
 */
const MAX_BAD_ROUNDS = 3

/** ⚠️ In memory on purpose: it is about one live turn, not about the task's durable history. */
const badRounds = new Map<string, number>()

function clearBadRounds(taskId: string): void {
  badRounds.delete(taskId)
}

/**
 * Tell the organizer what was wrong, and count it.
 *
 * ⛔ **It never guesses a winner.** On the third failure the debate is handed to a person with
 * every position on the thread, unsynthesised, and the reply says so: an unarbitrated debate is
 * still N useful answers, and a fabricated agreement is worse than none.
 */
function badRound(taskId: string, reason: string): string {
  const n = (badRounds.get(taskId) ?? 0) + 1
  badRounds.set(taskId, n)
  if (n < MAX_BAD_ROUNDS) {
    return `That call was not accepted: ${reason} (attempt ${n} of ${MAX_BAD_ROUNDS})`
  }
  badRounds.delete(taskId)
  return (
    `That call was not accepted: ${reason} — and that was attempt ${MAX_BAD_ROUNDS}. Stop here. ` +
    'Do not invent an agreement: every seat’s position is already on this thread, and a person ' +
    'will read them unsynthesised. Call `await_human` with what went wrong.'
  )
}

export function apiAgent(_ctx: ApiContext): Pick<Api, AgentMethod> {
  return {
    /**
     * The worker's native route back to the task record.
     *
     * ⛔ Without a reference: session → open run → task. With one, the named task — but only in
     * the caller's own project (two tasks with no project count as sharing it). A worker needs
     * the previous thread to recover an earlier reference, and the sibling a handoff names, but
     * may not turn that into fleet-wide read authority merely by changing an argument in an MCP
     * call: a reference that names nothing, or names a task elsewhere, is refused.
     */
    'agent.taskRead': async (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own) return null
      const ref = (p.task ?? '').trim()
      if (!ref) {
        return { task: own, messages: messagesFor(own.id), runs: runsFor(own.id) }
      }
      const resolved = resolveAccessibleTask(own, ref, { allowArchivedProject: true })
      if (!resolved.ok) {
        throw new Error(resolved.reason)
      }
      return {
        task: resolved.task,
        messages: messagesFor(resolved.task.id),
        runs: runsFor(resolved.task.id)
      }
    },
    'agent.taskList': (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own || !run) {
        const reason = 'this session is not working on a task'
        return { ok: false, tasks: [], total: 0, reason, reply: `Cannot list tasks: ${reason}` }
      }
      let candidates: Task[]
      const rawProj = p.project?.trim()
      if (rawProj && rawProj.toLowerCase() !== 'all') {
        const resolved = resolveTargetProject(rawProj)
        if (!resolved.ok) {
          return { ok: false, tasks: [], total: 0, reason: resolved.reason, reply: `Cannot list tasks: ${resolved.reason}` }
        }
        const denied = projectAllowedByMandate(own, resolved.project.id)
        if (denied) {
          return { ok: false, tasks: [], total: 0, reason: denied, reply: `Cannot list tasks: ${denied}` }
        }
        candidates = listTasks({ projectId: resolved.project.id })
      } else if (rawProj?.toLowerCase() === 'all' || own.projectId === null) {
        candidates = listTasks().filter((t) => projectAllowedByMandate(own, t.projectId) === null)
      } else {
        candidates = listTasks({ projectId: own.projectId })
      }

      const rawStatuses = p.status
        ? (Array.isArray(p.status) ? p.status : p.status.split(','))
            .map((s) => s.trim())
            .filter(Boolean)
        : []
      if (rawStatuses.length > 0) {
        const invalid = rawStatuses.filter((s) => !VALID_TASK_STATUSES.has(s))
        if (invalid.length > 0) {
          const reason = `invalid status filter: ${invalid.join(', ')} (valid: ${[...VALID_TASK_STATUSES].join(', ')})`
          return { ok: false, tasks: [], total: 0, reason, reply: `Cannot list tasks: ${reason}` }
        }
        const wanted = new Set(rawStatuses)
        candidates = candidates.filter((t) => wanted.has(t.status))
      }

      const total = candidates.length
      const limit = Math.min(200, Math.max(1, Math.trunc(p.limit ?? 50)))
      const projNames = new Map<string, string>()
      for (const proj of listProjects(true)) {
        projNames.set(proj.id, proj.name)
      }
      const tasks = [...candidates]
        .sort((a, b) => b.updatedAt - a.updatedAt || b.seq - a.seq)
        .slice(0, limit)
        .map((t) => ({
          id: t.id,
          seq: t.seq,
          title: t.title,
          status: t.status,
          priority: t.priority,
          kind: t.kind,
          projectId: t.projectId,
          projectName: t.projectId ? (projNames.get(t.projectId) ?? null) : null,
          branch: t.branch,
          holdReason: t.holdReason,
          notBefore: t.notBefore,
          updatedAt: t.updatedAt,
          dependsOn: t.dependsOn
        }))
      const lines = tasks.map((t) => {
        const where = t.projectName ? ` [${t.projectName}]` : ''
        const hold = t.holdReason ? ` — ${t.holdReason}` : ''
        const deps = t.dependsOn.length > 0 ? ` (deps: ${t.dependsOn.length})` : ''
        return `t${t.seq} · ${t.status} · ${t.priority}${where}${deps}: ${t.title.slice(0, 120)}${hold}`
      })
      const reply =
        tasks.length === 0
          ? 'No matching tasks found.'
          : `${total} task(s)${total > tasks.length ? ` (showing ${tasks.length})` : ''}:\n${lines.join('\n')}`
      return { ok: true, tasks, total, reply }
    },
    'agent.taskResume': async (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own || !run) {
        const reason = 'this session is not working on a task'
        return { ok: false, reason, reply: `Cannot resume task: ${reason}` }
      }
      const action = p.action ?? 'resume'
      if (!VALID_RESUME_ACTIONS.has(action)) {
        const reason = `invalid action "${action}" (expected resume, resolve_retry, land, pause, or cancel)`
        return { ok: false, reason, reply: `Cannot resume task: ${reason}` }
      }
      const resolved = resolveAccessibleTask(own, p.task, { allowArchivedProject: false })
      if (!resolved.ok) {
        return { ok: false, action, reason: resolved.reason, reply: `Cannot ${action} task: ${resolved.reason}` }
      }
      const target = resolved.task
      if (target.id === own.id) {
        const reason = `cannot call task_resume on your own task (t${own.seq})`
        return { ok: false, action, reason, reply: reason }
      }
      const projectName = resolved.project?.name ?? null
      const summary = (t: Task) => ({
        id: t.id,
        seq: t.seq,
        title: t.title,
        status: t.status,
        projectId: t.projectId,
        projectName,
        branch: t.branch,
        holdReason: t.holdReason
      })

      let resolvedWorkerId: string | null | undefined
      const hasRouting =
        p.worker !== undefined || p.model !== undefined || p.effort !== undefined || p.tags !== undefined
      if (p.worker !== undefined) {
        const w = resolveWorkerRef(p.worker)
        if (!w.ok) {
          return { ok: false, action, reason: w.reason, reply: `Cannot ${action} t${target.seq}: ${w.reason}` }
        }
        resolvedWorkerId = w.workerId
      }

      const trimmedMsg = p.message?.trim() ?? ''

      try {
        if (action === 'pause' || action === 'cancel') {
          const restingState = action === 'pause' ? 'paused_user' : 'cancelled'
          const settled = await cancelTask(target.id, {
            restingState,
            requestedBy: 'controller',
            reason: trimmedMsg || `requested by t${own.seq}`
          })
          return {
            ok: true,
            action,
            outcome: settled.status,
            task: summary(settled),
            reply: `t${settled.seq}${projectName ? ` (${projectName})` : ''} ${action === 'pause' ? 'paused' : 'cancelled'} -> ${settled.status}.`
          }
        }

        if (action === 'land') {
          addMessage(target.id, 'system', `Landing requested by t${own.seq}`)
          const res = await relandTask(target.id)
          const fresh = requireTask(target.id)
          const reply = res.ok
            ? `Landed t${fresh.seq}${projectName ? ` (${projectName})` : ''} (status: ${fresh.status}).`
            : `Could not land t${fresh.seq}: ${res.reason ?? 'unknown reason'}`
          return {
            ok: res.ok,
            action: 'land',
            landed: res.ok,
            task: summary(fresh),
            ...(res.reason ? { reason: res.reason } : {}),
            reply
          }
        }

        if (action === 'resolve_retry') {
          const holdReason = target.holdReason
          if (hasRouting) {
            if (resolvedWorkerId !== undefined) {
              reassignForResolveRetry(target.id, {
                workerId: resolvedWorkerId,
                model: p.model ?? null,
                modelPolicy: null,
                effort: p.effort ?? null,
                ...(p.tags !== undefined ? { modelTags: p.tags ?? [] } : {})
              })
            } else {
              applyTaskModel(target.id, {
                ...(p.model !== undefined ? { model: p.model } : {}),
                ...(p.effort !== undefined ? { effort: p.effort } : {}),
                ...(p.tags !== undefined ? { modelTags: p.tags } : {})
              })
            }
            setHoldReason(target.id, holdReason)
          }
          addMessage(target.id, 'system', `Resolve & retry requested by t${own.seq}`)
          if (trimmedMsg) {
            addMessage(target.id, 'human', `[From t${own.seq}]: ${trimmedMsg}`)
          }
          const res = await resolveRetryOnTask(target.id)
          if (!res.ok) {
            const fresh = requireTask(target.id)
            return {
              ok: false,
              action: 'resolve_retry',
              reason: res.reason,
              task: summary(fresh),
              reply: `Could not resolve & retry t${fresh.seq}: ${res.reason}`
            }
          }
          const admitted = admit(target.id)
          if (admitted.status === 'ready') nudgeScheduler()
          emit({ type: 'task.changed', task: admitted })
          const depNote = admitted.status === 'blocked' ? unmetDepSuffix(admitted) : ''
          return {
            ok: true,
            action: 'resolve_retry',
            outcome: admitted.status,
            task: summary(admitted),
            reply: `Resolve & retry started for t${admitted.seq}${projectName ? ` (${projectName})` : ''} -> ${admitted.status}${depNote}.`
          }
        }

        // action === 'resume'
        if (target.status === 'completed' && !trimmedMsg) {
          const reason = `t${target.seq} is already completed; pass \`message\` with follow-up instructions to reopen it`
          return { ok: false, action: 'resume', reason, task: summary(target), reply: reason }
        }

        if (hasRouting) {
          if (resolvedWorkerId !== undefined) {
            applyTaskWorker(target.id, {
              workerId: resolvedWorkerId,
              ...(p.model !== undefined ? { model: p.model } : {}),
              ...(p.effort !== undefined ? { effort: p.effort } : {}),
              ...(p.tags !== undefined ? { modelTags: p.tags } : {})
            })
          } else {
            applyTaskModel(target.id, {
              ...(p.model !== undefined ? { model: p.model } : {}),
              ...(p.effort !== undefined ? { effort: p.effort } : {}),
              ...(p.tags !== undefined ? { modelTags: p.tags } : {})
            })
          }
        }

        if (target.status === 'running' || target.status === 'assigned') {
          if (!trimmedMsg) {
            return {
              ok: true,
              action: 'resume',
              outcome: 'already_running',
              task: summary(requireTask(target.id)),
              reply: `t${target.seq} is already ${target.status}.`
            }
          }
          const noteText = `[From t${own.seq}]: ${trimmedMsg}`
          const msgId = addMessage(target.id, 'human', noteText)
          const delivered = deliverToLiveSession(target.id, msgId, noteText, true, { drainQueued: true })
          const fresh = requireTask(target.id)
          emit({ type: 'task.changed', task: fresh })
          return {
            ok: true,
            action: 'resume',
            outcome: delivered ? 'delivered' : 'queued',
            task: summary(fresh),
            reply: `Sent message to t${fresh.seq} (${delivered ? 'delivered to live session' : 'queued for next turn'}).`
          }
        }

        if (target.status === 'ready' || target.status === 'blocked') {
          if (trimmedMsg) addMessage(target.id, 'human', `[From t${own.seq}]: ${trimmedMsg}`)
          const admitted = admit(target.id)
          if (admitted.status === 'ready') nudgeScheduler()
          emit({ type: 'task.changed', task: admitted })
          const depNote = admitted.status === 'blocked' ? unmetDepSuffix(admitted) : ''
          return {
            ok: true,
            action: 'resume',
            outcome: admitted.status,
            task: summary(admitted),
            reply: `t${admitted.seq}${projectName ? ` (${projectName})` : ''} is ${admitted.status}${depNote}.`
          }
        }

        if (target.status === 'scheduled') {
          db().prepare('update tasks set not_before = null where id = ?').run(target.id)
          addMessage(target.id, 'system', `Resumed by t${own.seq}`)
          if (trimmedMsg) addMessage(target.id, 'human', `[From t${own.seq}]: ${trimmedMsg}`)
          const admitted = admit(target.id)
          if (admitted.status === 'ready') nudgeScheduler()
          emit({ type: 'task.changed', task: admitted })
          const depNote = admitted.status === 'blocked' ? unmetDepSuffix(admitted) : ''
          return {
            ok: true,
            action: 'resume',
            outcome: admitted.status,
            task: summary(admitted),
            reply: `Resumed scheduled t${admitted.seq}${projectName ? ` (${projectName})` : ''} -> ${admitted.status}${depNote}.`
          }
        }

        voidQuestionsForTask(target.id, `resumed by t${own.seq}`)
        db()
          .prepare(
            'update tasks set cancel_json = null, not_before = null, hold_reason = null, hold_until = null, finish_asked_at = null where id = ?'
          )
          .run(target.id)
        addMessage(target.id, 'system', `Resumed by t${own.seq}`)
        if (trimmedMsg) addMessage(target.id, 'human', `[From t${own.seq}]: ${trimmedMsg}`)
        continueTask(target.id)
        const admitted = admit(target.id)
        if (admitted.status === 'ready') nudgeScheduler()
        emit({ type: 'task.changed', task: admitted })
        const depNote = admitted.status === 'blocked' ? unmetDepSuffix(admitted) : ''
        return {
          ok: true,
          action: 'resume',
          outcome: admitted.status,
          task: summary(admitted),
          reply: `Resumed t${admitted.seq}${projectName ? ` (${projectName})` : ''} -> ${admitted.status}${depNote}.`
        }
      } catch (err) {
        const reason = errorMessage(err)
        return { ok: false, action, reason, reply: `Cannot ${action} t${target.seq}: ${reason}` }
      }
    },
    'agent.taskModify': (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own || !run) {
        const reason = 'this session is not working on a task'
        return { ok: false, reason, reply: `Cannot modify task: ${reason}` }
      }
      const resolved = resolveAccessibleTask(own, p.task, { allowArchivedProject: false })
      if (!resolved.ok) {
        return { ok: false, reason: resolved.reason, reply: `Cannot modify task: ${resolved.reason}` }
      }
      const target = resolved.task
      const project = resolved.project
      const projectName = project?.name ?? null

      const hasAny =
        p.title !== undefined ||
        p.priority !== undefined ||
        p.notBefore !== undefined ||
        p.finishPolicy !== undefined ||
        p.workspaceMode !== undefined ||
        p.completionMode !== undefined ||
        p.sessionSharing !== undefined ||
        p.autoCompact !== undefined ||
        p.objective !== undefined ||
        p.handoff !== undefined ||
        p.message !== undefined ||
        p.worker !== undefined ||
        p.model !== undefined ||
        p.effort !== undefined ||
        p.tags !== undefined ||
        (p.addDependsOn?.length ?? 0) > 0 ||
        (p.removeDependsOn?.length ?? 0) > 0
      if (!hasAny) {
        const reason = 'no fields provided to modify'
        return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
      }

      // Pre-validate inputs before mutating.
      if (p.title !== undefined && !p.title.trim()) {
        const reason = 'title cannot be empty'
        return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
      }
      const validPriorities: ReadonlySet<string> = new Set<Priority>(['P0', 'P1', 'P2', 'P3'])
      if (p.priority !== undefined && !validPriorities.has(p.priority)) {
        const reason = `priority must be one of P0, P1, P2, P3 (got "${p.priority}")`
        return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
      }
      const now = Date.now()
      let nextNotBefore: number | null | undefined
      if (p.notBefore !== undefined) {
        if (p.notBefore === null || (typeof p.notBefore === 'string' && !p.notBefore.trim())) {
          nextNotBefore = null
        } else {
          const parsed = parseScheduleTime(p.notBefore, now)
          if (!parsed.ok) {
            return { ok: false, reason: parsed.reason, reply: `Cannot modify t${target.seq}: ${parsed.reason}` }
          }
          if (parsed.ms <= now) {
            const reason = `not_before must be in the future (got ${new Date(parsed.ms).toISOString()}; current time is ${new Date(now).toISOString()})`
            return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
          }
          nextNotBefore = parsed.ms
        }
      }
      const effectiveMode =
        project && p.finishPolicy !== undefined
          ? resolveWorkspaceMode(
              { workspaceMode: p.workspaceMode ?? target.workspaceMode },
              project
            ).mode
          : null
      if (project && p.finishPolicy !== undefined && effectiveMode === 'trunk') {
        const conflict = trunkPolicyConflict(
          resolveFinishPolicy({ ...target, finishPolicy: p.finishPolicy }, project).policy
        )
        if (conflict) {
          const reason = `t${target.seq} works in the trunk: ${conflict}`
          return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
        }
      }
      let nextObjective: Task['objective'] | undefined
      if (p.objective !== undefined) {
        if (p.objective === null || p.objective === 'inherit') {
          nextObjective = 'inherit'
        } else if (p.objective in PRESETS) {
          nextObjective = PRESETS[p.objective]
        } else {
          const reason = `unknown objective preset "${String(p.objective)}" (expected economy, balanced, velocity, quality, or inherit)`
          return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
        }
      }
      let resolvedWorkerId: string | null | undefined
      if (p.worker !== undefined) {
        const w = resolveWorkerRef(p.worker)
        if (!w.ok) {
          return { ok: false, reason: w.reason, reply: `Cannot modify t${target.seq}: ${w.reason}` }
        }
        resolvedWorkerId = w.workerId
      }

      const addDepTasks: Task[] = []
      for (const depRef of p.addDependsOn ?? []) {
        const depRes = resolveAccessibleTask(own, depRef, { allowArchivedProject: true })
        if (!depRes.ok) {
          const reason = `add_depends_on '${depRef}': ${depRes.reason}`
          return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
        }
        addDepTasks.push(depRes.task)
      }
      const removeDepTasks: Task[] = []
      for (const depRef of p.removeDependsOn ?? []) {
        const depRes = resolveAccessibleTask(own, depRef, { allowArchivedProject: true })
        if (!depRes.ok) {
          const reason = `remove_depends_on '${depRef}': ${depRes.reason}`
          return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
        }
        removeDepTasks.push(depRes.task)
      }

      try {
        const updated: string[] = []
        if (p.workspaceMode !== undefined) {
          setWorkspaceModeChecked(target.id, p.workspaceMode)
          updated.push('workspaceMode')
        }
        const patch: Parameters<typeof updateTask>[1] = {}
        if (p.title !== undefined) {
          patch.title = p.title.trim()
          updated.push('title')
        }
        if (p.priority !== undefined) {
          patch.priority = p.priority
          updated.push('priority')
        }
        if (nextNotBefore !== undefined) {
          patch.notBefore = nextNotBefore
          updated.push('notBefore')
        }
        if (p.finishPolicy !== undefined) {
          patch.finishPolicy = p.finishPolicy
          updated.push('finishPolicy')
        }
        if (p.completionMode !== undefined) {
          patch.completionMode = p.completionMode
          updated.push('completionMode')
        }
        if (p.sessionSharing !== undefined) {
          patch.sessionSharing = p.sessionSharing
          updated.push('sessionSharing')
        }
        if (p.autoCompact !== undefined) {
          patch.autoCompact = p.autoCompact
          updated.push('autoCompact')
        }
        if (nextObjective !== undefined) {
          patch.objective = nextObjective
          updated.push('objective')
        }
        if (Object.keys(patch).length > 0) {
          updateTask(target.id, patch)
        }
        if (p.handoff !== undefined) {
          const note = p.handoff?.trim() ?? ''
          if (note) {
            setTaskHandoff(target.id, note)
          } else {
            db().prepare('update tasks set handoff_note = null, updated_at = ? where id = ?').run(now, target.id)
          }
          updated.push('handoff')
        }
        if (resolvedWorkerId !== undefined) {
          applyTaskWorker(target.id, {
            workerId: resolvedWorkerId,
            ...(p.model !== undefined ? { model: p.model } : {}),
            ...(p.effort !== undefined ? { effort: p.effort } : {}),
            ...(p.tags !== undefined ? { modelTags: p.tags } : {})
          })
          updated.push('worker')
          if (p.model !== undefined) updated.push('model')
          if (p.effort !== undefined) updated.push('effort')
          if (p.tags !== undefined) updated.push('tags')
        } else if (p.model !== undefined || p.effort !== undefined || p.tags !== undefined) {
          applyTaskModel(target.id, {
            ...(p.model !== undefined ? { model: p.model } : {}),
            ...(p.effort !== undefined ? { effort: p.effort } : {}),
            ...(p.tags !== undefined ? { modelTags: p.tags } : {})
          })
          if (p.model !== undefined) updated.push('model')
          if (p.effort !== undefined) updated.push('effort')
          if (p.tags !== undefined) updated.push('tags')
        }
        for (const dep of addDepTasks) {
          attachDependency(target.id, dep.id)
        }
        if (addDepTasks.length > 0) updated.push(`addDependsOn(${addDepTasks.map((d) => `t${d.seq}`).join(',')})`)
        for (const dep of removeDepTasks) {
          detachDependency(target.id, dep.id)
        }
        if (removeDepTasks.length > 0) {
          updated.push(`removeDependsOn(${removeDepTasks.map((d) => `t${d.seq}`).join(',')})`)
        }
        if (p.message !== undefined && p.message.trim()) {
          addMessage(target.id, 'human', `[From t${own.seq}]: ${p.message.trim()}`)
          updated.push('message')
        }
        const needsAdmit =
          nextNotBefore !== undefined || addDepTasks.length > 0 || removeDepTasks.length > 0
        if (needsAdmit) {
          const admitted = admit(target.id)
          if (admitted.status === 'ready') nudgeScheduler()
        }
        addMessage(target.id, 'system', `Modified by t${own.seq} (${updated.join(', ')})`)
        const fresh = requireTask(target.id)
        emit({ type: 'task.changed', task: fresh })
        const depNote = fresh.status === 'blocked' ? unmetDepSuffix(fresh) : ''
        return {
          ok: true,
          task: {
            id: fresh.id,
            seq: fresh.seq,
            title: fresh.title,
            status: fresh.status,
            priority: fresh.priority,
            projectId: fresh.projectId,
            projectName,
            finishPolicy: fresh.finishPolicy,
            workspaceMode: fresh.workspaceMode,
            notBefore: fresh.notBefore,
            dependsOn: fresh.dependsOn
          },
          updated,
          reply: `Modified t${fresh.seq}${projectName ? ` (${projectName})` : ''} (${updated.join(', ')}); status: ${fresh.status}${depNote}.`
        }
      } catch (err) {
        const reason = errorMessage(err)
        return { ok: false, reason, reply: `Cannot modify t${target.seq}: ${reason}` }
      }
    },
    /** Read the caller's task project (or a named accessible project), re-read from disk. See `projectbrief.ts`. */
    'agent.projectSettings': (p) => readProjectBrief(p.sessionId, p.project),
    'agent.projectList': (p) => {
      const run = runForSession(p.sessionId)
      const task = run?.taskId ? getTask(run.taskId) : null
      if (!task || !run) return []
      const allowedIds = Array.isArray(task.mandate.projectIds)
        ? new Set(task.mandate.projectIds)
        : null
      return listProjects(false)
        .filter((proj) => !allowedIds || allowedIds.has(proj.id))
        .map((proj) => ({
          id: proj.id,
          name: proj.name,
          root: proj.root,
          vcs: proj.vcs,
          current: proj.id === task.projectId
        }))
    },
    'agent.delegationStatus': (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own) {
        return {
          ok: false,
          enabled: false,
          token: null,
          tiers: [],
          allowedTiers: [],
          allowedModels: [],
          reply: 'This session is not working on a task.'
        }
      }
      return delegationStatusFor(own, effectiveAutoModelTiers())
    },
    'agent.subtaskBrief': (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own) {
        return {
          ok: false,
          reply: 'This session is not working on a task.',
          counts: { total: 0, open: 0, running: 0, waiting: 0, completed: 0, failed: 0, cancelled: 0 },
          alarm: null
        }
      }
      const brief = buildSubtaskBrief(
        own.id,
        p.includeClosed !== undefined ? { includeClosed: p.includeClosed } : {}
      )
      return {
        ok: true,
        reply: brief.reply,
        counts: brief.counts,
        alarm: brief.alarm
      }
    },
    'agent.subtaskBriefAlarm': (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own) {
        return {
          ok: false,
          reply: 'This session is not working on a task.',
          alarm: {
            taskId: '',
            enabled: false,
            intervalMinutes: 30,
            earlyOnSettle: true,
            lastBriefAt: null,
            nextBriefAt: 0,
            reportedSettledIds: [],
            createdAt: 0,
            updatedAt: 0
          }
        }
      }
      const alarm = setSubtaskBriefAlarm(own.id, {
        ...(p.enabled !== undefined ? { enabled: p.enabled } : {}),
        ...(p.intervalMinutes !== undefined ? { intervalMinutes: p.intervalMinutes } : {}),
        ...(p.earlyOnSettle !== undefined ? { earlyOnSettle: p.earlyOnSettle } : {})
      })
      const reply = alarm.enabled
        ? `Subtask brief alarm enabled for t${own.seq}: every ${alarm.intervalMinutes}m, early on settle: ${alarm.earlyOnSettle ? 'on' : 'off'}.`
        : `Subtask brief alarm disabled for t${own.seq}.`
      return { ok: true, reply, alarm }
    },
    'agent.complete': async (p) => {
      await completeTask(p.sessionId, p.summary, undefined, {
        ...(p.prTitle ? { prTitle: p.prTitle } : {}),
        ...(p.prBody ? { prBody: p.prBody } : {})
      })
      return { ok: true as const }
    },
    /**
     * ⛔ The other terminal contract. It is deliberately *not* routed through `completeTask`: no
     * finish decision is taken, nothing is landed and nothing is claimed about the work. See
     * `parkForHuman`.
     */
    'agent.awaitHuman': (p) => parkForHuman(p.sessionId, p.reason, p.state),
    /**
     * ⛔ The one tool call whose *success* ends the run. A refusal, a bad path and an
     * already-granted directory all leave the turn open, because none of them is a reason to throw
     * one away. See `dirgrants.ts`.
     */
    'agent.requestDirectory': (p) =>
      requestDirectory({
        sessionId: p.sessionId,
        path: p.path,
        reason: p.reason,
        ...(p.state ? { state: p.state } : {})
      }),
    'agent.addDirectory': (p) =>
      addDirectory({
        sessionId: p.sessionId,
        path: p.path,
        ...(p.create !== undefined ? { create: p.create } : {}),
        ...(p.reason ? { reason: p.reason } : {}),
        ...(p.state ? { state: p.state } : {}),
        ...(p.restart !== undefined ? { restart: p.restart } : {})
      }),
    'agent.projectAdd': async (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own || !run) {
        const reason = 'this session is not working on a task'
        return { ok: false, reason, reply: `Project not added: ${reason}` }
      }
      const rawRoot = (p.root ?? '').trim()
      if (!rawRoot || !isAbsolute(rawRoot)) {
        const reason = `'${rawRoot}' is not an absolute directory path`
        return { ok: false, reason, reply: `Project not added: ${reason}` }
      }
      const root = canonicalPath(rawRoot)
      const existing = listProjects(true).find((proj) => samePath(proj.root, root))
      if (existing && existing.archivedAt === null) {
        const reason = `${root} is already registered as active project "${existing.name}" (${existing.id}). Use project_settings_update to change its settings.`
        return {
          ok: false,
          reason,
          reply: reason,
          project: {
            id: existing.id,
            name: existing.name,
            root: existing.root,
            vcs: existing.vcs,
            configPath: existing.configPath
          }
        }
      }
      try {
        if (existing) {
          let project = addProject({ root, ...(p.name ? { name: p.name } : {}) })
          if (p.checks !== undefined) project = setProjectChecks(project.id, p.checks)
          if (p.postLanding !== undefined) project = setProjectPostLanding(project.id, p.postLanding)
          if (p.policy && Object.keys(p.policy).length > 0) {
            project = await applyProjectPolicy(project.id, p.policy)
          }
          let grantedDirectory: boolean | undefined
          let restarted: boolean | undefined
          let grantNote = ''
          if (p.grantDirectory) {
            const grant = await addDirectory({
              sessionId: p.sessionId,
              path: project.root,
              create: false,
              reason: `added project ${project.name}`,
              restart: p.restart ?? true
            })
            grantedDirectory = grant.ok
            restarted = grant.restarted
            grantNote = ` ${grant.reply}`
          }
          return {
            ok: true,
            restored: true,
            project: {
              id: project.id,
              name: project.name,
              root: project.root,
              vcs: project.vcs,
              configPath: project.configPath
            },
            ...(grantedDirectory !== undefined ? { grantedDirectory } : {}),
            ...(restarted !== undefined ? { restarted } : {}),
            reply: `Restored project "${project.name}" (${project.id}) at ${project.root} [${project.vcs}].${grantNote}`
          }
        }

        const existedBefore = existsSync(root)
        const created = await createProject({
          root,
          ...(p.name ? { name: p.name } : {}),
          createDirectory: p.createDirectory ?? true,
          ...(p.initVcs ? { initVcs: p.initVcs } : {}),
          ...(p.scaffoldingGit ? { scaffoldingGit: p.scaffoldingGit } : {}),
          ...(p.workspaceLocation ? { workspaceLocation: p.workspaceLocation } : {}),
          ...(p.workspaceRoot !== undefined ? { workspaceRoot: p.workspaceRoot } : {}),
          ...(p.checks !== undefined ? { checks: p.checks } : {}),
          ...(p.policy ? { policy: p.policy } : {})
        })
        const createdDirectory = !existedBefore && existsSync(root)
        let project = created.project
        if (p.postLanding !== undefined) {
          project = setProjectPostLanding(project.id, p.postLanding)
        }
        let grantedDirectory: boolean | undefined
        let restarted: boolean | undefined
        let grantNote = ''
        if (p.grantDirectory) {
          const grant = await addDirectory({
            sessionId: p.sessionId,
            path: project.root,
            create: false,
            reason: `added project ${project.name}`,
            restart: p.restart ?? true
          })
          grantedDirectory = grant.ok
          restarted = grant.restarted
          grantNote = ` ${grant.reply}`
        }
        const warnText = created.warnings.length > 0 ? ` Warnings: ${created.warnings.join('; ')}.` : ''
        return {
          ok: true,
          createdDirectory,
          warnings: created.warnings,
          project: {
            id: project.id,
            name: project.name,
            root: project.root,
            vcs: project.vcs,
            configPath: project.configPath
          },
          ...(grantedDirectory !== undefined ? { grantedDirectory } : {}),
          ...(restarted !== undefined ? { restarted } : {}),
          reply: `Added project "${project.name}" (${project.id}) at ${project.root} [${project.vcs}]${createdDirectory ? ' (created directory)' : ''}.${warnText}${grantNote}`
        }
      } catch (err) {
        const reason = errorMessage(err)
        return { ok: false, reason, reply: `Project not added: ${reason}` }
      }
    },
    'agent.projectUpdateSettings': async (p) => {
      const run = runForSession(p.sessionId)
      const own = run?.taskId ? getTask(run.taskId) : null
      if (!own || !run) {
        const reason = 'this session is not working on a task'
        return { ok: false, reason, reply: `Project settings not updated: ${reason}` }
      }
      const allowedIds = Array.isArray(own.mandate.projectIds) ? new Set(own.mandate.projectIds) : null
      let target: Project | null
      if (p.project !== undefined && p.project.trim()) {
        const resolved = resolveTargetProject(p.project)
        if (!resolved.ok) return { ok: false, reason: resolved.reason, reply: `Project settings not updated: ${resolved.reason}` }
        if (allowedIds && !allowedIds.has(resolved.project.id)) {
          const reason = `project "${resolved.project.name}" is outside this task's mandate.projectIds`
          return { ok: false, reason, reply: `Project settings not updated: ${reason}` }
        }
        target = resolved.project
      } else {
        target = own.projectId ? getProject(own.projectId) : null
        if (!target) {
          const reason = 'this task has no project; pass `project` (name, id, or root path)'
          return { ok: false, reason, reply: `Project settings not updated: ${reason}` }
        }
      }
      const hasPolicy = Boolean(p.policy && Object.keys(p.policy).length > 0)
      const hasName = p.name !== undefined && p.name.trim().length > 0
      const hasChecks = p.checks !== undefined
      const hasPostLanding = p.postLanding !== undefined
      if (!hasName && !hasChecks && !hasPostLanding && !hasPolicy) {
        const reason = 'no settings provided to update'
        return { ok: false, reason, reply: `Project settings not updated: ${reason}` }
      }
      try {
        // Validate landingTarget before mutating name, checks, or postLanding.
        if (p.policy?.landingTarget !== undefined && p.policy.landingTarget.trim() && projectUsesGitBranches(target)) {
          const refusal = await landingTargetRefusal(target.root, p.policy.landingTarget.trim())
          if (refusal) throw new Error(refusal)
        }
        const updated: string[] = []
        let project = target
        if (hasName) {
          project = renameProject(project.id, p.name!.trim())
          updated.push('name')
        }
        if (hasChecks) {
          project = setProjectChecks(project.id, p.checks!)
          updated.push('checks')
        }
        if (hasPostLanding) {
          project = setProjectPostLanding(project.id, p.postLanding!)
          updated.push('postLanding')
        }
        if (hasPolicy) {
          project = await applyProjectPolicy(project.id, p.policy!)
          updated.push(...Object.keys(p.policy!))
        }
        return {
          ok: true,
          updated,
          project: {
            id: project.id,
            name: project.name,
            root: project.root,
            vcs: project.vcs,
            configPath: project.configPath
          },
          reply: `Updated project "${project.name}" (${updated.join(', ')}).`
        }
      } catch (err) {
        const reason = errorMessage(err)
        return { ok: false, reason, reply: `Project settings not updated: ${reason}` }
      }
    },
    'agent.createTask': (p) => {
      const run = runForSession(p.sessionId)
      const parent = run?.taskId ? getTask(run.taskId) : null
      if (!parent || !run) {
        return { ok: false, reason: 'this session is not working on a task' }
      }
      let targetProject = parent.projectId ? getProject(parent.projectId) : null
      let targetProjectId = parent.projectId
      if (p.project !== undefined) {
        const resolved = resolveTargetProject(p.project)
        if (!resolved.ok) return resolved
        targetProject = resolved.project
        targetProjectId = resolved.project.id
      }
      const crossProject = targetProjectId !== (parent.projectId ?? null)
      // ⛔ Aggregation is a landing fact, and landing is the daemon's job — prose in the child's
      // prompt cannot do it. Measured on t519, 2026-09-17: five pieces were each told "commit on
      // your branch, do NOT land to main", the agent obeyed to the letter, and the finish policy
      // merged the first finisher straight into main anyway, because nothing had told the *daemon*
      // otherwise. With `aggregate` the child lands into this task's own branch, the way a split
      // piece lands into its plan branch, and nothing reaches the trunk until this task lands it.
      let landingTarget: string | undefined
      if (p.aggregate) {
        if (crossProject) {
          return {
            ok: false,
            reason:
              'cannot use `aggregate` when filing into another project: a branch can only ' +
              'aggregate into a parent in the same project'
          }
        }
        const branch =
          parent.branch ??
          (targetProject && projectUsesGitBranches(targetProject)
            ? branchNameFor(parent.seq, branchTitleFor(targetProject, parent.title), parent.branchUnit)
            : null)
        if (!branch) {
          return {
            ok: false,
            reason:
              'this task has no branch to aggregate into, so file the follow-up normally instead'
          }
        }
        landingTarget = branch
      }
      const validPriorities: ReadonlySet<string> = new Set<Priority>(['P0', 'P1', 'P2', 'P3'])
      if (p.priority !== undefined && !validPriorities.has(p.priority)) {
        return { ok: false, reason: `priority must be one of P0, P1, P2, P3 (got "${p.priority}")` }
      }
      const filedAt = Date.now()
      let notBefore: number | undefined
      if (p.notBefore !== undefined) {
        const parsed = parseScheduleTime(p.notBefore, filedAt)
        if (!parsed.ok) return { ok: false, reason: parsed.reason }
        if (parsed.ms <= filedAt) {
          return {
            ok: false,
            reason: `not_before must be in the future (got ${new Date(parsed.ms).toISOString()}; current time is ${new Date(filedAt).toISOString()})`
          }
        }
        notBefore = parsed.ms
      }
      try {
        // ⛔ Bounded by construction: createTask narrows the mandate, shares the budget, enforces the
        // depth and fan-out caps and merges near-duplicates. Nothing here has to be trusted.
        //
        // ⚠️ Filed as **`paused_user`** first, then admitted or not. The risk assessment needs the task's
        // inherited mandate and budget to judge it, and those exist only once it is created - so the
        // safe order is create-held, assess, release. A task that reaches `ready` before it has been
        // assessed can be dispatched by the very next tick.
        const task = createTask({
          title: p.title,
          ...(p.prompt ? { prompt: p.prompt } : {}),
          projectId: targetProjectId,
          parentTaskId: parent.id,
          status: 'paused_user',
          ...(p.priority ? { priority: p.priority } : {}),
          ...(notBefore !== undefined ? { notBefore } : {}),
          createdBy: {
            kind: 'agent',
            workerId: run.workerId,
            sessionId: p.sessionId,
            runId: run.id
          },
          ...(p.assigneeHint ? { assigneeHint: p.assigneeHint } : {}),
          ...(landingTarget ? { landingTarget } : {})
        })
        // A merge into a near-duplicate returns the *existing* task, which has already been through
        // this. Re-gating it would re-open a decision somebody may have already made.
        if (task.createdAt >= filedAt) admitAgentTask(task.id)
        // ⛔ Read back, not echoed: a merge into a near-duplicate returns the existing task, whose
        // target is whatever it already was rather than what was just asked for.
        const filed = getTask(task.id)
        return {
          ok: true,
          seq: task.seq,
          projectId: filed?.projectId ?? targetProjectId,
          projectName: targetProject?.name ?? null,
          ...(filed?.status ? { status: filed.status } : {}),
          ...(filed?.notBefore ? { notBefore: filed.notBefore } : {}),
          ...(filed?.landingTarget ? { landingTarget: filed.landingTarget } : {})
        }
      } catch (err) {
        return { ok: false, reason: errorMessage(err) }
      }
    },
    /**
     * File a whole Plan & Split, once the operator has approved it.
     *
     * ⛔ **Validated, then approved, then written — in that order.** The operator is never shown a
     * plan that cannot be filed, so every rule `applySplit` enforces is checked *before* the card is
     * raised. And nothing is written until they answer, so a refusal costs a message rather than a
     * cleanup.
     *
     * ⚠️ This blocks for as long as the operator takes, and it holds the planner's worker slot while
     * it does — `awaitingHumanReservations` counts an `awaiting_human` task against `maxConcurrent`
     * so that the answer can resume a warm session. That is the price of a structural approval, and
     * it is the same price `ask_human` already pays.
     */
    'agent.split': async (p) => {
      const run = runForSession(p.sessionId)
      const parent = run?.taskId ? getTask(run.taskId) : null
      if (!parent || !run) {
        return { ok: false, reply: 'This session is not working on a task, so it cannot split one.' }
      }

      // ⭐ An approval already answered, named by its card: the pieces are the ones the operator saw,
      //    read back from the card rather than re-sent. See `approvedSplit`.
      let pieces = p.pieces ?? []
      let approvedCard: Extract<ReturnType<typeof approvedSplit>, { ok: true }> | null = null
      if (p.approval) {
        const found = approvedSplit(parent.id, p.approval)
        if (!found.ok) return { ok: false, reply: `Nothing was filed: ${found.reason}` }
        approvedCard = found
        pieces = found.pieces
      }
      const precheck = validateSplit(parent, pieces)
      if (!precheck.ok) {
        return { ok: false, reply: `That split was not filed: ${precheck.reason}` }
      }

      // ⛔ The same pieces again are the same card, never a second one (t1228). See `sameSplitCard`.
      const earlier = approvedCard ? null : sameSplitCard(parent.id, pieces)
      if (earlier?.answered) {
        const found = approvedSplit(parent.id, earlier.questionId)
        if (found.ok) approvedCard = found
      } else if (earlier) {
        return {
          ok: true,
          reply:
            `These pieces are already with the operator as card ${earlier.questionId.slice(0, 8)}, and ` +
            'nothing was filed. STOP HERE and do none of that work yourself. You are started again when ' +
            'they answer, and an approval names that card for you to file by.'
        }
      }

      // The wording lives in `split.ts` beside the filing rules it has to agree with.
      const approval = splitApprovalFor(parent, pieces)
      const delegating = isDelegation(parent)
      let tokenAuthorized = false
      if (delegating && !approvedCard) {
        if (p.token !== undefined) {
          if (!parent.mandate.delegationToken || p.token !== parent.mandate.delegationToken) {
            return {
              ok: false,
              reply:
                'That split was not filed: invalid or expired delegation token. Call `delegation_status` to ' +
                'check whether delegation is enabled, inspect allowed tiers/models, and obtain the current token.'
            }
          }
          tokenAuthorized = true
        } else if (
          !pendingDelegateRequest(parent.id) &&
          (parent.mandate.delegationToken ||
            (parent.mandate.allowedTiers?.length ?? 0) > 0 ||
            (parent.mandate.allowedModels?.length ?? 0) > 0)
        ) {
          return {
            ok: false,
            reply:
              'That split was not filed: delegation requires a session token. Call `delegation_status` first ' +
              'to inspect allowed tiers/models and pass its `token` to `task_split`.'
          }
        }
      }
      // ⛔ **A person's `/delegate` or a valid session delegation token is the approval.**
      const requested = delegating && (pendingDelegateRequest(parent.id) || tokenAuthorized)
      const resolution = requested
        ? null
        : approvedCard
          ? approvedCard.resolution
          : await askQuestion({
            sessionId: p.sessionId,
            origin: 'task_split',
            kind: 'choice',
            header: approval.header,
            question: approval.question,
            options: approval.options,
            // ⭐ Kept with the card, so an answer that arrives after this call has gone can still be
            //    filed by naming it. See `QuestionAction`.
            action: { kind: 'split', pieces }
          })

      if (resolution?.deferred) {
        // ⛔ The helper's shape: the card is filed and this run has already ended. Nothing is filed
        //    until the operator approves *and* the resumed agent names the card.
        const card = resolution.deferred.questionId.slice(0, 8)
        return {
          ok: true,
          reply:
            `The pieces are with the operator for approval as card ${card}. This run has ended — STOP ` +
            'HERE and do none of that work yourself. You are started again when they answer. If they ' +
            `approved, run \`${AGENT_CLI_COMMAND} task_split --approval ${card}\` to file exactly the ` +
            'pieces they saw (do not send the pieces again); if they did not, revise the plan from what ' +
            'they said.'
        }
      }

      const approved =
        resolution === null ||
        (resolution.status === 'answered' && resolution.answer?.optionIds?.includes('approve'))
      if (!approved && resolution) {
        // ⚠️ The operator's own words go back verbatim. A planner told only "refused" has nothing to
        // revise towards and will re-file something very close to what was just turned down.
        const note = resolution.answer?.text?.trim()
        return {
          ok: false,
          reply:
            resolution.status === 'answered'
              ? `The operator did not approve that split.${note ? ` They said: ${note}` : ''} ` +
                'Revise the plan and call task_split again, or ask them what they would prefer.'
              : `Nobody answered, so nothing was filed (${resolution.status}). Stop here rather than guessing.`
        }
      }

      const result = applySplit(
        parent.id,
        pieces,
        { kind: 'agent', workerId: run.workerId, sessionId: p.sessionId, runId: run.id },
        parent.childDefaults,
        { requested }
      )
      if (!result.ok) return { ok: false, reply: `That split was not filed: ${result.reason}` }
      if (approvedCard) markSplitFiled(approvedCard.questionId)

      const seqs = result.children.map((c) => c.seq)
      const named = seqs.map((s) => `t${s}`).join(', ')

      if (delegating && parent.kind === 'conversation') {
        // ⚠️ The conversation carries on: nothing blocks and the run stays open. The reply says what
        //    will come back and that the work is no longer this session's to do.
        return {
          ok: true,
          seqs,
          reply:
            `Delegated as ${named}. Do not start that work yourself. Tell the person in a sentence ` +
            'what you delegated, then end your turn. When every piece has settled you are told how ' +
            'each turned out, and then you review them and merge what you want into your branch.'
        }
      }
      if (delegating) {
        // ⛔ Same stop as a planner's, for the same reason: the task is `blocked` on its pieces and
        //    the run must end at that durable transition, not whenever the agent takes the hint.
        await endPlannerForSplit(p.sessionId)
        return {
          ok: true,
          seqs,
          reply:
            `Delegated as ${named}. This task now waits for ${seqs.length === 1 ? 'it' : 'them'} to settle. ` +
            'STOP NOW — do not start that work yourself. You will be started again automatically ' +
            'with how each piece turned out; then review them, merge what you want into your ' +
            'branch, and finish the task.'
        }
      }

      // ⛔ The split's wait costs neither agent time nor a run-held claim.  Do not rely on the
      // planner following the reply below and exiting: the run must stop at the durable transition
      // to `blocked`, while its children are still running.
      await endPlannerForSplit(p.sessionId)

      return {
        ok: true,
        seqs,
        // ⛔ **This text is load-bearing.** It tells the planner to stop, because an agent that keeps
        // working after splitting is spending a billed turn on work it has just delegated — and it
        // says what will wake it, so stopping does not read as abandoning the task.
        reply:
          `Filed ${seqs.length} pieces: ${named}. This task now waits ` +
          'for all of them to settle. STOP NOW — do not start any of this work yourself. You will be ' +
          'started again automatically, with a summary of how every piece turned out, and your job ' +
          'then is to review the result as a whole and finish the task.'
      }
    },
    /**
     * The organizer's one move per round.
     *
     * ⛔ **The deterministic fallback is written first, and it never guesses a winner.** An
     * organizer that calls this with something that will not validate is told exactly what is
     * wrong and may try again — up to `MAX_BAD_ROUNDS` times, after which the debate is handed to
     * a person with every position intact and unsynthesised. An unarbitrated debate is still N
     * useful answers; a fabricated agreement is worse than none.
     *
     * ⚠️ The converged path **blocks for as long as the operator takes**, and holds the
     * organizer's worker slot while it does — the same price `agent.split` and `ask_human` pay,
     * and for the same reason: the answer has to resume a session that still holds the debate.
     */
    'agent.debateRound': async (p) => {
      const run = runForSession(p.sessionId)
      const parent = run?.taskId ? getTask(run.taskId) : null
      if (!parent || !run) {
        return { ok: false, reply: 'This session is not working on a task, so it cannot run a debate round.' }
      }
      if (parent.kind !== 'debate' || !parent.debate) {
        return {
          ok: false,
          reply: `t${parent.seq} is not a Debate task. This tool is only for a debate's organizer.`
        }
      }

      const wantsContinue = p.continue === true
      const wantsConverge = p.converged === true
      if (wantsContinue === wantsConverge) {
        return { ok: false, reply: badRound(parent.id, 'call this with exactly one of `continue` or `converged`, not both and not neither.') }
      }

      if (wantsContinue) {
        // ⚠️ `continueTask` is synchronous, and `nextRound` depends on that: the seats have to have
        // left their settled status by the time it re-blocks this task.
        const result = nextRound(parent.id, p.briefs ?? [], (taskId) => {
          continueTask(taskId)
        })
        if (!result.ok) return { ok: false, reply: badRound(parent.id, result.reason) }
        clearBadRounds(parent.id)
        // ⛔ The organizer's run is stopped at the durable transition to `blocked`, exactly as a
        // planner's is after a split — not by trusting it to read the reply below and exit.
        await endPlannerForSplit(p.sessionId)
        const round = requireTask(parent.id).debate?.round ?? 0
        return {
          ok: true,
          reply:
            `Round ${round} is open: every seat has your brief and is answering it. STOP NOW — do ` +
            'not do any of this work yourself. You will be started again automatically when every ' +
            'seat has answered, with their positions in front of you.'
        }
      }

      const checked = validateAgreement({
        agreed: p.agreement ?? '',
        dissent: p.dissent ?? '',
        confidence: p.confidence ?? '',
        unresolved: p.unresolved ?? ''
      })
      if (!checked.ok) return { ok: false, reply: badRound(parent.id, checked.reason) }
      clearBadRounds(parent.id)

      const agreement = renderAgreement(checked.agreement)
      addMessage(parent.id, 'agent', agreement, run.id)

      const resolution = await askQuestion({
        sessionId: p.sessionId,
        origin: 'debate',
        kind: 'choice',
        header: `t${parent.seq}: the debate has an answer — what now?`,
        question:
          `${seatsOf(parent.id).length} agents argued this out over ` +
          `${parent.debate.round} round(s). The organizer reports:

${agreement}

` +
          'Choose what happens next. Nothing is built and nothing is landed until you do.',
        options: DEBATE_VERDICTS.map((v) => ({
          id: v,
          label: DEBATE_VERDICT_LABELS[v],
          detail: DEBATE_VERDICT_DETAILS[v]
        }))
      })

      if (resolution.deferred) {
        // ⚠️ The verdict is applied when the operator answers — the parked-debate path `answerQuestion`
        //    already takes for an MCP-less organizer — so there is nothing left for this call to do.
        return {
          ok: true,
          reply:
            'Your agreement is on the thread and the operator has the five-way card. This run has ' +
            'ended — STOP HERE. Their verdict is applied when they answer, and you are started again ' +
            'if there is more for you to do.'
        }
      }

      const chosen = resolution.status === 'answered' ? verdictFromAnswer(resolution.answer) : null
      const words = resolution.answer?.text?.trim()
      if (resolution.status === 'answered' && !chosen && words) {
        // ⛔ Not "nobody answered": somebody did, in words, and an organizer told otherwise either
        // stops dead or — as t940's did — acts on the words with no verdict recorded (t957).
        return {
          ok: false,
          reply:
            `The operator answered in words and picked none of the five: "${words}". No verdict is ` +
            'recorded. If those words are a question, answer it. To act, call this again with ' +
            '`converged` and the same agreement so the operator can pick one — the verdict is what ' +
            'tells Warmstart this debate is past arbitration.'
        }
      }
      if (resolution.status !== 'answered' || !chosen) {
        return {
          ok: false,
          reply:
            `Nobody answered, so nothing happens yet (${resolution.status}). Your agreement is on ` +
            'the thread and the operator can still answer the card. Stop here rather than guessing ' +
            'which of the five they would have picked.'
        }
      }

      recordVerdict(parent.id, chosen)
      const note = resolution.answer?.text?.trim()
      addMessage(parent.id, 'system', `Verdict: ${DEBATE_VERDICT_LABELS[chosen]}`, run.id, [], {
        detail: note ? `The operator added: ${note}` : DEBATE_VERDICT_DETAILS[chosen]
      })

      if (chosen === 'discuss') {
        const became = becomeConversation(parent.id)
        if (!became.ok) return { ok: false, reply: `The verdict could not be applied: ${became.reason}` }
      }
      if (chosen === 'complete') {
        // ⛔ Without this the empty-branch guard hands a finished debate back to a person: the
        // agreement is on the thread and there is nothing on the branch, which is precisely the
        // shape `report-only` exists to describe.
        updateTask(parent.id, { finishPolicy: 'report-only' })
      }
      if (chosen === 'stop') {
        // ⛔ *Cancel is not delete.* Every position, every round and every run stays.
        await cancelTask(parent.id, {
          restingState: 'paused_user',
          reason: 'the operator stopped the work after reading the debate’s agreement',
          requestedBy: 'human'
        })
      }

      return {
        ok: true,
        verdict: chosen,
        reply:
          `The operator chose: ${DEBATE_VERDICT_LABELS[chosen]}.` +
          (note ? ` They said: ${note}` : '') +
          `\n\n` +
          verdictInstruction(chosen, '', '')
      }
    },
    'agent.depend': (p) => {
      const run = runForSession(p.sessionId)
      const parent = run?.taskId ? getTask(run.taskId) : null
      if (!parent) return { ok: false, reason: 'this session is not working on a task' }
      return addSplitDependency(parent.id, p.taskSeq, p.dependsOnSeq)
    },
    /**
     * Land a conversation's committed work without ending anything.
     *
     * ⛔ **Session → open run → task, and never a task id from the caller.** Every worker RPC here
     * is scoped to the run the calling process is actually serving; accepting an id would let an
     * agent land a branch belonging to a task it was never given.
     *
     * ⚠️ Deliberately *not* routed through `completeTask`: no finish decision is taken on the
     * task, the run stays open, and the agent goes on working in the branch this returns. The
     * refusals — wrong kind, dirty tree, no commits, no checks, no authority — all come back as
     * `reason`, which the tool passes through verbatim.
     */
    'agent.land': async (p) => {
      const run = runForSession(p.sessionId)
      if (!run?.taskId) return { ok: false, reason: 'this session is not working on a task' }
      const result = await landConversationWork(run.taskId, {
        sessionId: p.sessionId,
        ...(p.finishPolicy ? { finishPolicy: p.finishPolicy } : {}),
        // ⛔ The agent's own landing also checks that delegated work it was handed back is in the
        //    branch — or was set aside by name. See `delegationLandingBlocker`.
        delegation: { checkMerged: true, setAside: p.setAside ?? [] },
        ...(p.prTitle ? { prTitle: p.prTitle } : {}),
        ...(p.prBody ? { prBody: p.prBody } : {}),
        ...(p.summary ? { summary: p.summary } : {})
      })
      // ⚠️ The summary is recorded on the thread rather than used to decide anything. It is what
      // the agent says the landing contains, and the operator reads it beside the landing line.
      if (result.ok && p.summary?.trim()) {
        addMessage(run.taskId, 'agent', p.summary.trim(), run.id)
      }
      return result
    },
    'agent.handoff': (p) => {
      const run = runForSession(p.sessionId)
      if (run?.taskId) {
        setTaskHandoff(run.taskId, p.note)
        addMessage(run.taskId, 'agent', `Handoff recorded:
${p.note}`, run.id)
        // ⚠️ The evidence a quota wrap-up waits for; it ends early on this plus the turn's end.
        noteHandoffRecorded(run.id)
      }
      return { ok: true as const }
    }
  }
}

const VALID_TASK_STATUSES: ReadonlySet<string> = new Set<TaskStatus>([
  'ready',
  'blocked',
  'scheduled',
  'assigned',
  'running',
  'awaiting_human',
  'paused_quota',
  'paused_user',
  'landing_queued',
  'cancelling',
  'cancelled',
  'completed',
  'failed'
])

const VALID_RESUME_ACTIONS: ReadonlySet<string> = new Set([
  'resume',
  'resolve_retry',
  'land',
  'pause',
  'cancel'
])

function resolveTaskRef(ref: string): Task | null {
  const trimmed = ref.trim()
  if (!trimmed) return null
  const seqMatch = /^t?(\d+)$/i.exec(trimmed)
  return seqMatch ? (getTaskBySeq(Number(seqMatch[1])) ?? null) : (getTask(trimmed) ?? null)
}

function projectAllowedByMandate(own: Task, projectId: string | null): string | null {
  if (!Array.isArray(own.mandate.projectIds)) return null
  if (projectId === own.projectId) return null
  if (!projectId || !own.mandate.projectIds.includes(projectId)) {
    const name = projectId ? (getProject(projectId)?.name ?? projectId) : 'no project'
    return `project "${name}" is outside this task's mandate.projectIds`
  }
  return null
}

function resolveAccessibleTask(
  own: Task,
  ref: string,
  opts?: { allowArchivedProject?: boolean }
): { ok: true; task: Task; project: Project | null } | { ok: false; reason: string } {
  const trimmed = ref.trim()
  if (!trimmed) return { ok: false, reason: 'task reference cannot be empty' }
  const task = resolveTaskRef(trimmed)
  if (!task) return { ok: false, reason: `no task is recorded as '${trimmed}'` }
  if (task.deletedAt !== null) return { ok: false, reason: `t${task.seq} is deleted` }
  const denied = projectAllowedByMandate(own, task.projectId)
  if (denied) return { ok: false, reason: `t${task.seq}: ${denied}` }
  const project = task.projectId ? (getProject(task.projectId) ?? null) : null
  if (task.projectId && !project) {
    return { ok: false, reason: `t${task.seq}'s project is missing or deleted` }
  }
  if (project && !opts?.allowArchivedProject && project.archivedAt !== null) {
    return { ok: false, reason: `t${task.seq} belongs to archived project "${project.name}"` }
  }
  return { ok: true, task, project }
}

function resolveWorkerRef(
  ref: string | null
): { ok: true; workerId: string | null } | { ok: false; reason: string } {
  if (ref === null) return { ok: true, workerId: null }
  const trimmed = ref.trim()
  if (!trimmed || trimmed.toLowerCase() === 'auto') return { ok: true, workerId: null }
  const active = listWorkers().filter((w) => w.retiredAt === null)
  const byId = active.find((w) => w.id === trimmed)
  if (byId) return { ok: true, workerId: byId.id }
  const byExact = active.find((w) => w.label === trimmed)
  if (byExact) return { ok: true, workerId: byExact.id }
  const folded = trimmed.toLowerCase()
  const byFolded = active.filter((w) => w.label.toLowerCase() === folded)
  if (byFolded.length === 1) return { ok: true, workerId: byFolded[0]!.id }
  const avail = active.length > 0 ? ` Active workers: ${active.map((w) => w.label).join(', ')}.` : ''
  if (byFolded.length > 1) {
    return {
      ok: false,
      reason: `worker "${trimmed}" matches multiple workers (${byFolded.map((w) => `${w.label} [${w.id}]`).join(', ')}); pass an id.${avail}`
    }
  }
  return { ok: false, reason: `no active worker matches "${trimmed}".${avail}` }
}

function unmetDepSuffix(task: Task): string {
  if (task.dependsOn.length === 0) return ''
  const waiting = task.dependsOn
    .map((id) => getTask(id))
    .filter((d): d is Task => Boolean(d && d.deletedAt === null && d.status !== 'completed'))
    .map((d) => `t${d.seq} (${d.status})`)
  return waiting.length > 0 ? ` (waiting on ${waiting.join(', ')})` : ''
}

/**
 * Resolve a target project by id, exact name, filesystem root path (`samePath`), or unique
 * case-insensitive name. Active projects only — archived or missing ones fail with what IS open.
 */
function resolveTargetProject(
  ref: string
): { ok: true; project: Project } | { ok: false; reason: string } {
  const trimmed = ref.trim()
  if (!trimmed) return { ok: false, reason: 'project cannot be empty' }
  const active = listProjects(false)
  const available =
    active.length > 0
      ? ` Active projects: ${active.map((proj) => `${proj.name} (${proj.root})`).join(', ')}.`
      : ' No active projects are registered.'
  const byId = active.find((proj) => proj.id === trimmed)
  if (byId) return { ok: true, project: byId }
  const byExactName = active.find((proj) => proj.name === trimmed)
  if (byExactName) return { ok: true, project: byExactName }
  if (isAbsolute(trimmed)) {
    const byPath = active.find((proj) => samePath(proj.root, trimmed))
    if (byPath) return { ok: true, project: byPath }
  }
  const folded = trimmed.toLowerCase()
  const byFoldedName = active.filter((proj) => proj.name.toLowerCase() === folded)
  if (byFoldedName.length === 1) return { ok: true, project: byFoldedName[0]! }
  if (byFoldedName.length > 1) {
    return {
      ok: false,
      reason:
        `project name "${trimmed}" matches multiple projects ` +
        `(${byFoldedName.map((proj) => `${proj.name} [${proj.id}]`).join(', ')}); pass an id or root path`
    }
  }
  const archived = listProjects(true).find(
    (proj) =>
      proj.archivedAt !== null &&
      (proj.id === trimmed ||
        proj.name.toLowerCase() === folded ||
        (isAbsolute(trimmed) && samePath(proj.root, trimmed)))
  )
  if (archived) {
    return {
      ok: false,
      reason: `project "${archived.name}" is archived and cannot receive new tasks.${available}`
    }
  }
  return { ok: false, reason: `no active project matches "${trimmed}".${available}` }
}
