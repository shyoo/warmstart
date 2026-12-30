import { WorkerModelPicker, workerModelCatalog, workerModelLabel, type WorkerModelChoice } from './WorkerModelPicker'
import { sessionEnded } from '@shared/protocol'
import { Fragment, memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react'
import {
  EPOCH_BRIEF_MODE_LABELS,
  formatLandingProgress,
  resolveModelChoice,
  SHARING_LABELS,
  type Compaction,
  type CompletionModeChoice,
  type EpochBriefMode,
  type EpochStrategyChoice,
  type WorkspaceMode,
  type WorkspaceModeChoice,
  type FinishPolicyChoice,
  type Attachment,
  type LandingProgress,
  type Objective,
  type ObjectiveChoice,
  type ResolvedAutoCompact,
  type ResolvedCompletionMode,
  type ResolvedEpochPolicy,
  type ResolvedFinishPolicy,
  type ResolvedSessionSharing,
  type Run,
  type SessionSharingChoice,
  type Task,
  type TaskCommit,
  type TaskDiffSummary,
  type TaskEpoch,
  type TaskEpochPolicy,
  type TaskMessage,
  hasPendingSchedule
} from '@shared/tasks'
import type { AdapterInfo, ModelOptions, Session, SubtaskBriefAlarmState } from '@shared/protocol'
import type { ManualReview, QualityReview } from '@shared/review'
import { autoModelCount } from '@shared/modelroutes'
import { isOrchestratorModelId } from '@shared/orchestrator'
import { tagsLabel } from '@shared/modeltags'
import { rpc, useActivity, useDaemonEvents, useNow, type ActivityLine, type FleetEntry } from '../lib/daemon'
import { currentTaskEventSeq, observeTasks, runTimingTaskId } from '../lib/refresh'
import { isSubmitKey, useUiSettings } from '../lib/uisettings'
import { ImageChips, usePastedImages } from '../lib/pasteimages'
import { Pill, PillOptions, type PillOption } from './Pill'
import { SplitButton } from './SplitButton'
import { currentTargetId, useIsRemote } from '../lib/target'
import { SettingSwitch } from './SettingRow'
import { TaskQuestions } from './Questions'
import { AddDependency, candidatesFor, DependencyList, useTaskCandidates } from './Dependencies'
import { showsLiveOutput } from '../lib/live'
import { supersededAskIds } from '../lib/compactionstatus'
import { useScrolledPast } from '../lib/scrolledpast'
import { isNearPageBottom, shouldJumpToThreadBottom } from '../lib/threadscroll'
import { effectiveWorkspaceMode, isTaskOrchestrating } from '../lib/finishlevel'
import { outcomeHintStale } from '../lib/composeoutcome'
import { codeSpans } from '../lib/codespans'
import { bubbleSide, buildThreadItems, promptAnchors, runActivityAnchors, type ThreadItem } from '../lib/threadbubble'
import { EXPAND_STEP_MESSAGES, foldThreadItems } from '../lib/threadfold'
import { duration, tokens, when } from '../lib/format'
import { Money, taskPriceTitle } from './Price'
import { modelLabel } from '../lib/modelname'
import {
  activeTime,
  activeTimeTitle,
  CANCELLABLE,
  chronologicalTimeline,
  kindLabel,
  latestRunEntry,
  pieceSettings,
  plannedAssignment,
  statusHintFor,
  statusToneFor,
  elapsed,
  hasQuotaGate,
  holdGlance,
  isWorking,
  turnEnded,
  routerPicksModel,
  routerChoosesModel,
  autoModelLabel,
  statusLabel,
  COMPLETABLE,
  STOPPABLE,
  taskLabel,
  Working,
  workspacePathFor,
  STATUS_TONE
} from '../lib/taskview'
import { errorMessage } from '@shared/errors.js'
import { stripAnsi } from '@shared/ansi'
import { clearReplyDraft, draftCommand, draftImages, readReplyDraft, writeReplyDraft } from '../lib/replydraft'
import { scratchAttachments } from '../lib/composerscratch'
import { commandForEvent, commandMatches, leadingCommand, type ThreadCommand } from '@shared/commands'
import { useAction } from '../lib/useAction'
import { TaskDetailStore, viewFor } from '../lib/threaddetail'
import { TaskSettingPicker } from './TaskSettingPicker'
import { ProposeUpstream } from './thread/ProposeUpstream'
import { CacheCost, Fact, ModelFact, SessionFact } from './thread/Facts'
import { completeTitle, Decide, QuotaDecide, QuotaOverride, usePendingWork, type PendingWorkState } from './thread/Decide'
import { AssignPills, reassignApplyPayload, taskRouteOptions, useReassignChoice, type ReassignChoice } from './thread/Reassign'
import { DelegateNotice, DelegatePill } from './thread/DelegatePill'
import { artifactsOf, counts, DiffPanel, TaskArtifacts, useTaskDiffSummary } from './thread/DiffPanel'
import { sameSource, useDiffPane } from '../lib/diffpane'
import { ActivityDisclosure, PromptChip } from './thread/Disclosure'
import { CheckIcon, ChevronDownIcon, CopyIcon, InfoIcon, ReturnKeyIcon, SendArrowIcon, SlashCommandIcon, SparkleIcon } from './UiIcons'
import { DebateBoard } from './thread/DebateBoard'
import { CompactionRow, ReviewRow, RunRow } from './thread/RunRow'
import { LedgerPeek } from './thread/LedgerPeek'
import { SideTimeline } from './thread/SideTimeline'
import { TitleEditor } from './thread/TitleEditor'
import { SideToggle } from './thread/SideToggle'
import { effectiveSide, readThreadSide, toggleSide, writeThreadSide, type ThreadSide } from '../lib/threadside'
import { FoldedMarkdown, Markdown } from './thread/Markdown'
import {
  completionChoice,
  epochStrategyChoice,
  formatEpochContextGauge,
  workspaceChoice,
  finishChoice,
  objectiveChoice,
  priorityChoice,
  ranOnLabel,
  sharingChoice,
  workerChoice,
  paceNote
} from '../lib/threadview'

export interface TaskDetailData {
  task: Task
  messages: TaskMessage[]
  runs: Run[]
  sessions: Session[]
  /** Optional so a cached detail from a previous build renders rather than crashing. */
  compactions?: Compaction[]
  /** Ordered epochs for this task (Epoch 1, Epoch 2, ...). */
  epochs?: TaskEpoch[]
  /** Effective resolved epoch policy (task → project → fleet). */
  resolvedEpochPolicy?: ResolvedEpochPolicy
  /** Inherited epoch policy (project → fleet, ignoring task overrides). */
  inheritedEpochPolicy?: ResolvedEpochPolicy
  /** Every quality review of this task, newest first. Optional for the same reason as above. */
  reviews?: QualityReview[]
  /** Direct operator ratings, kept separately because they have no peer-review rubric. */
  manualReviews?: ManualReview[]
  /**
   * Every commit this task landed, oldest first.
   *
   * ⛔ **The branch is gone and this is what is left.** A landed task's workspace is released and
   * its branch retired within seconds of finishing, so *"where did this work go"* has no answer
   * anywhere else in the pane. Optional for the same reason the two above are: a detail cached by
   * an older build has no such field and must still render.
   */
  commits?: TaskCommit[]
  activity: ActivityLine[]
  /** How many tasks are held at `blocked` waiting on this one. Counted by the daemon. */
  blocking: number
  dependencies?: Task[]
  dependents?: Task[]
  /** The task that filed this one — a Plan & Split planner, for a piece of a split. */
  parent?: Task | null
  /** The pieces this task filed, for a planner. Ordered as filed, failures included. */
  children?: Task[]
  /** Active or last-configured subtask brief alarm for this task, when any (t1767). */
  subtaskBriefAlarm?: SubtaskBriefAlarmState | null
  /** The project's upstream remote when its fork is home (t903) — what offers Propose upstream. */
  upstreamRemote?: string | null
  /** The branch this task lands onto, which the Commit and Land labels name (t907). */
  landingTarget?: string | null
  resolvedFinish?: ResolvedFinishPolicy
  resolvedSharing?: ResolvedSessionSharing
  inheritedFinish?: ResolvedFinishPolicy
  inheritedSharing?: ResolvedSessionSharing
  inheritedCompletion?: ResolvedCompletionMode
  inheritedWorkspaceMode?: WorkspaceMode
  inheritedAutoCompact?: ResolvedAutoCompact
  /** Whether the adapter this task would run on can be asked to compact. A capability, not a choice. */
  compactionCapable?: boolean
  inheritedObjective?: Objective
  resolvedObjective?: Objective
  previewPrompt?: string
}

// A fresh [] here would defeat Thread's memo on every one-second ledger tick for an idle task.
const EMPTY_ACTIVITY: ActivityLine[] = []

export function ThreadLoadingView({
  back,
  error,
  onRetry
}: {
  back: React.ReactNode
  error: string | null
  onRetry: () => void
}): React.JSX.Element {
  if (error !== null) {
    return (
      <div className="empty-inline">
        {back}
        <p>Could not load this task.</p>
        <p className="dim">{error}</p>
        <button className="btn" onClick={onRetry}>
          Retry
        </button>
      </div>
    )
  }
  return (
    <div className="empty-inline">
      {back}
      <p className="dim">Loading…</p>
    </div>
  )
}

/**
 * One task, as a place you can be.
 *
 * ⛔ **Its own route, not a pane under the table.** It used to render below the list, which meant a
 * project with forty tasks put the thing you had just clicked on below forty rows of the thing you
 * had clicked it from — and the more work a project had, the further the reading was pushed off
 * screen. Being a route also makes the selection survivable: Back returns here, and a task being
 * re-sorted or filtered out of the list cannot move you off the task you are reading.
 *
 * ⚠️ This fetches its own data. Nothing is passed in but an id, so the same component serves a task
 * inside a project and one belonging to no project at all.
 */
export function TaskThread({
  taskId,
  fleet,
  onBack,
  backLabel = 'Tasks',
  onOpenTask,
  scratchpad
}: {
  taskId: string
  /** Only so a worker id can be drawn as the name of an account. */
  fleet: FleetEntry[]
  onBack: () => void
  backLabel?: string
  onOpenTask?: (taskId: string) => void
  /**
   * The project's scratchpad, drawn in the status pane's place when the operator asks for it (t1011).
   * ⚠️ A node, not a project: only the page that knows the project can build one, and a thread opened
   * from somewhere with no project (Unassigned, Quality Review) passes none and gets no button.
   */
  scratchpad?: React.ReactNode
}): React.JSX.Element {
  const { activity, activityCounts, seed } = useActivity({ taskId })
  const now = useNow(1000)

  // ⛔ A detail is held only for the task the route names (`lib/threaddetail.ts`). This used to be a
  // bare `useState` that took whichever `task.get` answered last, so a slow read of the task you had
  // just left put its thread — and its composer — back under the new route (t936's question was
  // delivered to t948 twice).
  const [loadError, setLoadError] = useState<{ taskId: string; message: string } | null>(null)
  const [store] = useState(
    () =>
      new TaskDetailStore<TaskDetailData>(async (id) => {
        try {
          const reqSeq = currentTaskEventSeq()
          const reqTarget = currentTargetId()
          const got = await rpc('task.get', { id })
          setLoadError((prev) => (prev?.taskId === id ? null : prev))
          // Seed the tail once from whatever the daemon is holding, so opening a task that is already
          // running does not start from a blank pane. Events take over from here.
          if (got) {
            observeTasks([got.task], reqSeq, reqTarget)
            seed(got.task.id, got.activity, got.activityCount)
          }
          return got
        } catch (err) {
          setLoadError({ taskId: id, message: errorMessage(err) })
          throw err
        }
      }, taskId)
  ) // ⚠️ `seed` is a stable callback (`useActivity`), so the first one is the only one needed.
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot)
  const { detail, missing } = viewFor(state, taskId)

  const refresh = useCallback(() => store.refresh().catch(() => {}), [store])

  useEffect(() => {
    setLoadError((prev) => (prev?.taskId === taskId ? prev : null))
    store.open(taskId)
    void store.refresh().catch(() => {})
  }, [store, taskId])

  useDaemonEvents((event) => {
    // ⚠️ Narrowed to this task. The pane used to re-fetch on every `task.changed` the fleet emitted,
    // which on a busy fleet is a fetch a second for a task nothing is happening to.
    if (
      event.type === 'task.changed' &&
      (event.task.id === taskId || event.task.parentTaskId === taskId)
    ) {
      void refresh()
    }
    if (runTimingTaskId(event) === taskId) void refresh()
  })

  const back = (
    <button className="btn btn--ghost back-to-list" onClick={onBack} title={`Back to ${backLabel}`}>
      ← {backLabel}
    </button>
  )

  if (missing) {
    return (
      <div className="empty-inline">
        {back}
        <p>That task is no longer here.</p>
        <p className="dim">It may have been deleted since this pane was opened.</p>
      </div>
    )
  }

  if (!detail) {
    return (
      <ThreadLoadingView
        back={back}
        error={loadError?.taskId === taskId ? loadError.message : null}
        onRetry={() => {
          setLoadError(null)
          void refresh()
        }}
      />
    )
  }

  return (
    <TaskDetail
      // ⛔ Keyed by the task: the composer's draft, its pending send and every pill belong to one task.
      key={detail.task.id}
      detail={detail}
      activity={activity[detail.task.id] ?? EMPTY_ACTIVITY}
      activityCount={activityCounts[detail.task.id]}
      fleet={fleet}
      blocking={detail.blocking}
      now={now}
      refresh={refresh}
      back={back}
      onOpenTask={onOpenTask}
      scratchpad={scratchpad}
    />
  )
}

/**
 * One task, opened.
 *
 * ⛔ Two columns, and which fact goes in which is the whole design. The **left** is the conversation
 * — what was said, what is being said right now, and the box for saying the next thing; it is the
 * only part a person reads in order. The **right** is the ledger — who is on it, on which session,
 * for how long, at what cost. Everything on the right used to be either absent or spread through
 * prose in the thread, which meant "which session is this running on?" was answerable only by
 * reading a paragraph the daemon happened to have written.
 */
function TaskDetail({
  detail,
  activity,
  activityCount,
  fleet,
  blocking,
  now,
  refresh,
  back,
  onOpenTask,
  scratchpad
}: {
  detail: TaskDetailData
  /** The live tail, kept outside the detail so it survives a re-fetch of it. */
  activity: ActivityLine[]
  /** Monotonic step count for the current turn, including any steps omitted past the buffer cap. */
  activityCount?: number
  fleet: FleetEntry[]
  /** How many tasks are waiting on this one — the concrete consequence of finishing it or not. */
  blocking: number
  now: number
  refresh: () => Promise<void>
  /** The way back to the list. Passed in, because what "back" means depends on where you came from. */
  back: React.ReactNode
  onOpenTask?: (taskId: string) => void
  scratchpad?: React.ReactNode
}): React.JSX.Element {
  // ⭐ Which pane stands beside the conversation (t1011): the status ledger, the project's scratchpad,
  // or neither. One at a time, remembered across tasks.
  const hasScratchpad = scratchpad !== undefined && scratchpad !== null
  const [storedSide, setStoredSide] = useState<ThreadSide>(readThreadSide)
  const side = effectiveSide(storedSide, hasScratchpad)
  const chooseSide = (clicked: 'status' | 'scratchpad'): void => {
    const next = toggleSide(side, clicked)
    setStoredSide(next)
    writeThreadSide(next)
  }
  const {
    task,
    messages,
    runs,
    sessions,
    compactions = [],
    dependencies = [],
    dependents = [],
    parent = null,
    children = [],
    subtaskBriefAlarm = null,
    reviews = [],
    manualReviews = [],
    commits = [],
    epochs = []
  } = detail
  const timeline = useMemo(
    () => chronologicalTimeline(runs, compactions, reviews),
    [runs, compactions, reviews]
  )
  const hasActiveRun = runs.some((r) => !r.endedAt)
  const timelineNow = hasActiveRun ? now : 0
  const epochNumById = useMemo(
    () => new Map(epochs.map((e) => [e.id, e.epochNum])),
    [epochs]
  )
  const activeEpoch = epochs.find((e) => e.status === 'active' || e.status === 'rolling_out')
  const currentEpochNum = activeEpoch?.epochNum ?? task.currentEpochNum ?? 1
  const [epochModalOpen, setEpochModalOpen] = useState(false)
  // The two boxes the peek stands in for, once each has scrolled off the top. State rather than
  // refs: the timeline box is rendered only once there is a run, and `useScrolledPast` has to
  // re-observe when the node arrives. See `LedgerPeek`.
  const [ledgerBox, setLedgerBox] = useState<HTMLElement | null>(null)
  const [timelineBox, setTimelineBox] = useState<HTMLElement | null>(null)
  const timelineDetailsRef = useRef<HTMLDetailsElement | null>(null)
  const setTimelineRef = useCallback((node: HTMLDetailsElement | null) => {
    timelineDetailsRef.current = node
    setTimelineBox(node)
  }, [])
  const diffPane = useDiffPane()
  const onOpenFile = useCallback(
    (filePath: string) => {
      diffPane.open({ taskId: task.id, source: { kind: 'file', path: filePath }, viewMode: 'rendered' })
    },
    [diffPane, task.id]
  )
  // Opening a task lands at the bottom of its thread, where the recent conversation is — a long
  // thread otherwise opens at the top. Once per navigation, never per render: a thread growing
  // under a running agent must not yank back a person who scrolled up to read.
  const threadBottom = useRef<HTMLDivElement | null>(null)
  const jumpedForTask = useRef<string | null>(null)
  // ⚠️ Whether the reader is (still) at the bottom of the whole page, kept outside React state so
  // updating it on every scroll event never schedules a render. The right pane can be taller than
  // the thread, so the thread's bottom is not necessarily the page's bottom.
  const stickToBottom = useRef(false)
  useLayoutEffect(() => {
    if (!shouldJumpToThreadBottom(jumpedForTask.current, task.id)) return
    jumpedForTask.current = task.id
    threadBottom.current?.scrollIntoView({ block: 'end' })
    const scroller = threadBottom.current?.closest('.content')
    stickToBottom.current =
      scroller instanceof HTMLElement &&
      isNearPageBottom(scroller.scrollHeight, scroller.scrollTop, scroller.clientHeight)
  }, [task.id])
  // ⭐ **New content keeps a reader who is already at the bottom pinned there.** An agent's reply
  // landing while the composer sits under it used to leave the thread scrolled to wherever it was
  // — nothing here re-jumped except the once-per-task landing above. `SessionStream` already pins
  // its own live tail the same way; this is the thread-page version of it, scoped to the page's
  // own `.content` scroll container rather than a nested pane. ⛔ The page bottom, not the thread
  // anchor: the adjacent ledger/diff pane may extend below the composer.
  useEffect(() => {
    const scroller = threadBottom.current?.closest('.content')
    if (!(scroller instanceof HTMLElement)) return
    const onScroll = (): void => {
      stickToBottom.current = isNearPageBottom(
        scroller.scrollHeight,
        scroller.scrollTop,
        scroller.clientHeight
      )
    }
    scroller.addEventListener('scroll', onScroll, { passive: true })
    return () => scroller.removeEventListener('scroll', onScroll)
  }, [])
  // ⚠️ **After every render, not on a dependency list.** Messages, the live activity tail and
  // intermediate steps all grow the thread without `task.id` changing, and deriving the same
  // dependency list `Thread` computes its items from would duplicate that logic here. Reading
  // `stickToBottom.current` and calling `scrollIntoView` sets no state, so this cannot loop — the
  // same reasoning `useScrolledPast`'s remeasure carries.
  useLayoutEffect(() => {
    if (!stickToBottom.current) return
    const scroller = threadBottom.current?.closest('.content')
    if (scroller instanceof HTMLElement) scroller.scrollTop = scroller.scrollHeight
  })
  // ⛔ A jump up releases the pin itself. The `scroll` event that would otherwise release it
  // arrives a frame later, and a render landing inside that frame — or a hidden window, which is
  // not reliably handed scroll events at all (`test/ui.test.mjs`, 2026-09-16) — put the reader
  // straight back at the bottom they had just asked to leave (Windows CI, run 35405538191).
  const jumpTo = (box: HTMLElement | null): void => {
    stickToBottom.current = false
    box?.scrollIntoView({ block: 'start' })
  }
  const pastLedger = useScrolledPast(ledgerBox)
  const pastTimeline = useScrolledPast(timelineBox)
  const latestRun = pastTimeline ? latestRunEntry(timeline) : null
  // ⛔ An ask that died while a newer one on the same session landed reads "failed" by default,
  // which is what t446's preemption ask did for a day while the retry that compacted the session
  // sat orphaned. The dead one is superseded, and says so (see `compactionstatus.ts`).
  const superseded = useMemo(() => supersededAskIds(compactions), [compactions])
  // ⛔ Served, never compiled in — the renderer holds no cost models, and the capability flags that
  // decide whether an effort control exists at all live with the adapter, not here.
  const [modelOptions, setModelOptions] = useState<ModelOptions[]>([])
  const presetKey = useMemo(
    () => fleet.map((e) => `${e.worker.id}:${JSON.stringify([e.worker.orchestratorPresets, e.worker.identity?.discoveredModels, e.worker.identity?.availableModels])}`).join('|'),
    [fleet]
  )
  useEffect(() => {
    let active = true
    void rpc('model.options').then((value) => { if (active) setModelOptions(value) }).catch(() => {})
    return () => { active = false }
  }, [presetKey])
  // ⚠️ One read, beside the one above: the Delegate hint needs the next-dispatch worker's
  // adapter MCP capability, which neither the fleet entries nor the model options carry.
  const [adapters, setAdapters] = useState<AdapterInfo[]>([])
  const [smartRouteEnabled, setSmartRouteEnabled] = useState(false)
  useEffect(() => {
    void rpc('adapter.list')
      .then(setAdapters)
      .catch(() => setAdapters([]))
    void rpc('settings.get')
      .then((s) => setSmartRouteEnabled(Boolean(s.smartRouteEnabled)))
      .catch(() => setSmartRouteEnabled(false))
  }, [])
  const live = showsLiveOutput(task.status)
  const hasDiffTarget = Boolean(
    task.projectId &&
      (task.branch || commits.length > 0 || task.workspaceMode === 'trunk')
  )
  const diffState = useTaskDiffSummary(task.id, task.updatedAt, hasDiffTarget)
  const artifacts = useMemo(() => artifactsOf(diffState.summary), [diffState.summary])
  const resolve = async () => {
    await rpc('task.resolve', { id: task.id })
    await refresh()
  }
  const cancel = async () => {
    await rpc('task.cancel', { id: task.id })
    await refresh()
  }
  const startNow = async () => {
    await rpc('task.startNow', { id: task.id })
    await refresh()
  }
  // ⭐ One read of the workspace and one worker/model/effort pick, shared by the settle strip above
  // the composer and the composer's own buttons (t669).
  const resting = task.status === 'awaiting_human' || task.status === 'paused_user' || task.status === 'idle' || task.status === 'waiting_workers'
  const orchestrating = isTaskOrchestrating(children, subtaskBriefAlarm)
  const hold = holdGlance(task, now)
  const work = usePendingWork(task, resting, orchestrating)
  const liveSession = sessions.find(
    (s) => s.id === runs[0]?.sessionId && !sessionEnded(s.state)
  )
  // What the task is on *now*: the live session's account where there is one, else the account the
  // latest run was dispatched to. Null until something has run, which is what hides the row.
  const currentWorkerId = liveSession?.workerId ?? task.ranOn ?? null
  // ⚠️ Effort is not stamped on a run; the latest run's session observed it, live or closed.
  const lastSession = liveSession ?? sessions.find((s) => s.id === runs[0]?.sessionId) ?? null
  const choice = useReassignChoice(
    task,
    fleet,
    modelOptions,
    currentWorkerId
      ? {
          workerId: currentWorkerId,
          model: liveSession?.model || task.ranModel || runs[0]?.model || null,
          effort: lastSession?.effort ?? task.ranEffort ?? null
        }
      : null,
    smartRouteEnabled
  )
  const currentWorker = currentWorkerId
    ? { id: currentWorkerId, label: ranOnLabel({ ...task, ranOn: currentWorkerId }, fleet) ?? currentWorkerId }
    : null
  const currentModel = !!(liveSession?.model || task.ranModel || runs[0]?.model)
  const workspace = workspacePathFor(runs, sessions)
  // ⚠️ Empty for everything that is not a Plan & Split task, which is what keeps the ledger the same
  // shape it has always been for an ordinary one.
  const pieces = pieceSettings(task, fleet)
  const planned = plannedAssignment(parent, fleet)

  /**
   * What the *next* dispatch would ask for: the task's own pin, else the account's default, else the
   * CLI's choice — resolved by the same function the scheduler calls, so this cannot promise an
   * inheritance the dispatch does not perform.
   *
   * ⚠️ `selectableEffort` decides whether an effort is even part of the answer. On Antigravity it is
   * false and the effort is dropped at dispatch, so showing one here would describe a flag that is
   * never sent — and that the CLI would refuse if it were.
   */
  const assigned =
    fleet.find((e) => e.worker.id === (task.constraints.workerId || task.assignee))?.worker ?? null
  /**
   * Whether the worker the next dispatch resolves to can file splits by tool (t706, t1289).
   *
   * ⛔ Read off the adapter's declared capabilities (native MCP or CLI tool helper `agentCli`),
   * never off its id — and `null` while the list has not answered or nothing is pinned, which
   * stays silent rather than warning about a dispatch the scheduler has not resolved yet.
   */
  const liveAdapterCaps = liveSession
    ? (adapters.find((a) => a.id === liveSession.adapterId)?.capabilities ?? null)
    : null
  const delegateCanToolSplit: boolean | null = assigned
    ? (() => {
        const caps = adapters.find((a) => a.id === assigned.adapterId)?.capabilities
        return caps ? Boolean(caps.mcp || caps.agentCli) : null
      })()
    : null
  const assignedOptions = workerModelCatalog(modelOptions, assigned)
  const canSetEffort = assignedOptions?.selectableEffort ?? false
  // ⛔ With the account's own quota reading, because that is what the dispatch resolves against. A
  // worker with more than one model pool picks the emptier one at spawn time (`resolveModelChoice`),
  // so predicting without the reading here does not predict the same model the scheduler will run —
  // it silently returns the first pool's default and the ledger disagrees with its own run list.
  const assignedQuota = fleet.find((e) => e.worker.id === assigned?.id)?.quota
  const resolved = resolveModelChoice(
    task.constraints,
    assigned,
    canSetEffort,
    assignedQuota
  )
  const offered = assignedOptions?.models ?? []
  const resolvedSpec = offered.find((m) => m.id === (resolved.model ?? '')) ?? null
  // Effort needs both halves: a CLI that takes the flag, and a chosen model that has levels.
  /**
   * ⛔ **A worker with a routable-model allowlist has no single predictable model**, so this says so
   * rather than naming one. `resolveModelChoice` answers what the *account* defaults to; once an
   * operator widens a worker, `chooseTarget` scores each allowed model as its own candidate and the
   * winner is not knowable until the tick that dispatches. Naming the default here would be the
   * exact thing the comment above forbids — promising an inheritance the dispatch does not perform.
   * ⚠️ A task-level pin still wins and is still named: a pin is a mandate the router does not touch.
   */
  // ⚠️ `modelPolicy: 'inherit'` is a task-level answer too, even though it names no model: the
  // scheduler is told to take the account's default and score nothing, so the default *is* what the
  // next run asks for and saying "chosen at dispatch" would be reporting a decision nobody makes.
  // ⛔ The predicate itself lives in `taskview.tsx`, beside the list cell that asks the same
  // question. The row and the page it opens must not name different models for the same task.
  const routerPicks = routerPicksModel(task.constraints, assigned, resolved.modelSource)
  // ⛔ No account yet and no pin (an Auto worker): there is no default to resolve, and *CLI default*
  // was not what was filed. Say the model choice the task was filed with instead (t760).
  const unrouted = !task.constraints.workerId && !task.assignee && !task.constraints.model
  const requestedModel = {
    model: routerPicks || unrouted ? null : resolved.model,
    undecided: routerPicks || unrouted,
    ...(unrouted ? { label: autoModelLabel(task.constraints) } : {}),
    // ⛔ Dropped where the model in effect declares no levels, matching what the dispatch sends: an
    // account defaulting to `medium` inherits that level onto `claude-haiku-4-5`, which takes no
    // effort at all, and this row read *Haiku 4.5 Med* for a flag nothing applied.
    // ⚠️ Only where the model list actually describes it — an unlisted model says nothing about
    // its levels, and dropping there would hide one the CLI is really being sent.
    effort:
      unrouted ||
      isOrchestratorModelId(resolved.model) ||
      (resolvedSpec && resolvedSpec.effortLevels.length === 0)
        ? null
        : resolved.effort,
    source: unrouted
      ? 'as filed — the scheduler picks the account and the model together at dispatch'
      : routerPicks
      ? `chosen at dispatch from ${autoModelCount(assigned)} auto-routed models${assigned ? ` on ${assigned.label}` : ''}`
      : resolved.modelSource === 'task'
        ? 'pinned on this task'
        : resolved.modelSource === 'worker'
          ? `this account’s default${assigned ? ` (${assigned.label})` : ''}`
          : 'no model chosen — the CLI picks'
  }

  const pinnedWorkerId = task.constraints.workerId ?? ''
  const assignment = useAction(async (next: WorkerModelChoice, tags: string[] = []) => {
    if (next.model === '__smart__') {
      await rpc('task.setWorker', reassignApplyPayload({
        taskId: task.id, workerId: '', model: '__smart__', tags: [], filedEffort: null
      }))
    } else if (next.workerId !== pinnedWorkerId) {
      await rpc('task.setWorker', reassignApplyPayload({
        taskId: task.id, workerId: next.workerId, model: next.model, tags, filedEffort: next.effort ?? null
      }))
    } else {
      const auto = next.model === '__auto__'
      await rpc('task.setModel', {
        id: task.id, model: auto ? null : next.model || null,
        modelPolicy: auto ? 'auto' : next.model ? null : 'inherit',
        modelTags: tags, effort: next.effort ?? null
      })
    }
    await refresh()
  })
  const ledgerRoute: WorkerModelChoice = {
    workerId: pinnedWorkerId,
    model: task.constraints.model ?? (
      task.constraints.modelPolicy === 'smart'
        ? '__smart__'
        : task.constraints.modelPolicy === 'inherit'
          ? ''
          : '__auto__'
    ),
    effort: task.constraints.effort
  }
  const ledgerWorkers: PillOption[] = workerChoice(task, fleet).options.map((option) =>
    option.value ? option : { ...option, label: 'Auto worker', hint: 'Scheduler chooses the account' }
  )
  if (pinnedWorkerId && !ledgerWorkers.some((worker) => worker.value === pinnedWorkerId)) {
    ledgerWorkers.push({ value: pinnedWorkerId, label: assigned?.label ?? pinnedWorkerId, disabled: true })
  }
  const ledgerOptions = (workerId: string) => {
    const options = taskRouteOptions({
      fleet, options: modelOptions, workerId,
      tags: workerId === pinnedWorkerId && routerChoosesModel(task.constraints) ? task.constraints.modelTags ?? [] : [],
      onAutoTags: (tags) => void assignment.run({ workerId, model: '__auto__' }, tags),
      smartRouteEnabled,
      alreadySmartRouted: task.constraints.modelPolicy === 'smart'
    })
    if (!workerId && !pinnedWorkerId) options.push({ value: '', label: 'Account default', hint: 'Use the scheduled account’s default' })
    return options
  }
  const ledgerModelLabel = ledgerOptions(pinnedWorkerId).find((option) => option.value === ledgerRoute.model)?.label ??
      modelLabel(ledgerRoute.model) ?? ledgerRoute.model
  const ledgerTags = ledgerRoute.model === '__auto__' ? task.constraints.modelTags ?? [] : []
  const ledgerInvalid = pinnedWorkerId && task.constraints.model && offered.length > 0 &&
    !offered.some((model) => model.id === task.constraints.model)
  const ledgerModel = ledgerInvalid ? `Invalid model · ${ledgerModelLabel}`
    : ledgerRoute.model === '__smart__'
      ? autoModelLabel(task.constraints)
      : ledgerTags.length ? `Auto Model · ${tagsLabel(ledgerTags)}` : ledgerModelLabel

  return (
    <section className="detail">
      {/* ⛔ The way out comes first, above the title. A screen you navigate *to* needs its exit
          where the eye starts, not below a thread that can be a hundred messages long. */}
      <header className="detail-head">
        {back}
        {/* ⚠️ The label, not the prompt. The prompt is a paragraph and this is a page heading —
            and it is not lost by being summarised here: the first entry in the thread below is
            the full text, verbatim, which is what the agent was actually given. */}
        {/* ⛔ The heading is also the rename control (t479). */}
        <TitleEditor task={task} onRenamed={refresh} />
        <SideToggle side={side} hasScratchpad={hasScratchpad} onToggle={chooseSide} />
      </header>

      <div className={`detail-grid${side === 'none' ? ' detail-grid--solo' : side === 'scratchpad' ? ' detail-grid--scratch' : ''}`}>
        <div className="detail-main">
          {task.status === 'blocked' && (
            <div className="blocked-banner">
              <div className="blocked-banner-header">
                <span className="blocked-banner-title">
                  Blocked by {dependencies.length > 0 ? `${dependencies.length} prerequisite ${dependencies.length === 1 ? 'task' : 'tasks'}` : 'unmet dependencies'}
                </span>
                <span className="dim">Admitted automatically when prerequisites complete</span>
              </div>
              {dependencies.length > 0 && (
                <div className="blocked-banner-deps">
                  {dependencies.map((dep) => (
                    <button
                      key={dep.id}
                      type="button"
                      className="dep-link"
                      onClick={() => onOpenTask?.(dep.id)}
                      title={`Open t${dep.seq}: ${dep.title} (${statusLabel(dep)})`}
                    >
                      <span className="dep-seq">t{dep.seq}</span>
                      <span className="dep-title">{taskLabel(dep)}</span>
                      <span className={`status ${STATUS_TONE[dep.status] ?? ''}`}>
                        {statusLabel(dep)}
                        {isWorking(dep) && <Working />}
                      </span>
                    </button>
                  ))}
                </div>
              )}
            </div>
          )}

          {/* ⛔ **Above the thread, not inside it.** A debate's thread is N seats' worth of
              messages on N other tasks; what belongs on the organizer's page is the board — one
              column per seat, one row per round, the organizer's words between them, with each
              seat's unresolved citations beside its name. ⚠️ Every cell is agent output and is
              parsed as the closed markdown subset; nothing here renders raw HTML. */}
          <DebateBoard task={task} />

          <Thread
            key={task.id}
            messages={messages}
            runs={runs}
            activity={activity}
            activityCount={activityCount}
            live={live}
            landing={Boolean(task.landing)}
            landingProgress={task.landingProgress}
            now={now}
            working={!turnEnded(task)}
            onOpenFile={onOpenFile}
          />

          {/* ⛔ Between the conversation and the box for replying, because that is what it is: the
              agent's turn to speak ended with a question, and this is where the answer goes. In the
              ledger on the right it would read as a fact about the task rather than a prompt. */}
          <TaskQuestions taskId={task.id} taskStatus={task.status} />

          {detail.previewPrompt && task.status !== 'running' && (
            <div className="thread-preview-prompt">
              <span className="dim">next dispatch</span>
              <PromptChip prompt={detail.previewPrompt} title="Prompt to be sent on next dispatch" />
            </div>
          )}

          {/* ⛔ Shown around the composer, matching `Decide`: quota override decisions are an
              action on the work and belong where the operator gives instructions, not only in the
              read-only ledger on the right. */}
          {(hasQuotaGate(task, now) || (task.status === 'ready' && Boolean(task.holdReason))) &&
            task.status !== 'awaiting_human' && (
            <QuotaDecide
              task={task}
              fleet={fleet}
              modelOptions={modelOptions}
              now={now}
              choice={choice}
              canSwitchToTrunk={
                !detail.runs.some((r) => r.kind === 'work') &&
                effectiveWorkspaceMode(task.workspaceMode, detail.inheritedWorkspaceMode) !== 'trunk' &&
                (task.kind === 'conversation' ||
                  (task.finishPolicy !== 'inherit'
                    ? task.finishPolicy
                    : detail.inheritedFinish?.policy) !== 'pull-request') &&
                !/trunk of .* is currently held/i.test(task.holdReason ?? '')
              }
              onStop={cancel}
              onRefresh={refresh}
            />
          )}

          {/* ⛔ Here, with the composer, and not in the ledger on the right. All three answers to
              "a decision is wanted from you" are the same kind of thing — finish it, park it, or say
              what you want next — and two of them living in a column of read-only facts made the
              third look like the only one. */}
          {resting && (
            <Decide
              task={task}
              blocking={blocking}
              work={work}
              choice={choice}
              orchestrating={orchestrating}
              inheritedFinish={detail.inheritedFinish}
              inheritedWorkspaceMode={detail.inheritedWorkspaceMode}
              landingTarget={detail.landingTarget ?? null}
              onRefresh={refresh}
            />
          )}
          <Compose
            task={task}
            refresh={refresh}
            onStop={cancel}
            onComplete={resolve}
            blocking={blocking}
            work={work}
            choice={choice}
            delegateCanToolSplit={delegateCanToolSplit}
            liveAdapterCaps={liveAdapterCaps}
          />
          {/* The mark the open-task jump scrolls to: the bottom of the thread, above nothing. */}
          <div ref={threadBottom} aria-hidden="true" />
        </div>

        {/* ⚠️ `hidden`, not unmounted: the ledger keeps its open disclosures, pickers and the
            scrolled-past observers while the scratchpad has its column, and is there as it was when
            it comes back. */}
        <aside className="detail-side" hidden={side !== 'status'}>
          <div className="detail-side-box" ref={setLedgerBox}>
            <Fact label="status" className="fact--status">
              <span className={`status ${statusToneFor(task)}`} title={statusHintFor(task, now)}>
                {statusLabel(task)}
                {isWorking(task) && <Working />}
              </span>
              {task.gradingWorkerId ? (
                <button
                  type="button"
                  className="task-stop"
                  title="Stop this quality review. The task remains at rest."
                  onClick={() => void cancel()}
                >
                  Stop
                </button>
              ) : (
                CANCELLABLE.has(task.status) && task.status !== 'awaiting_human' && (
                  <button
                    type="button"
                    className="task-stop"
                    title="Stop the work and return this task to a resting state. Destroys nothing."
                    onClick={() => void cancel()}
                  >
                    Stop
                  </button>
                )
              )}
            </Fact>
            {task.landing && task.landingProgress && (
              <Fact label="landing" className="fact--waiting">
                <span>{formatLandingProgress(task.landingProgress, now)}</span>
              </Fact>
            )}
            {hold && (
              <Fact label={task.status === 'awaiting_human' ? 'wants' : 'waiting on'} className="fact--waiting">
                {/* ⚠️ Clamped, and scrollable past that (`.fact--waiting`): the full reason is a thread
                    message already, and this row is the status, not a second copy of it (t958). */}
                <span title={hold.full}>{hold.text}</span>
              </Fact>
            )}
            {/* ⛔ Offered only where the hold is one this fleet invented. See `QuotaOverride`. */}
            <QuotaOverride task={task} onChanged={refresh} />
            {/* ⛔ **The first thing the ledger says, because it changes what everything below it
                means.** A Plan & Split task is run twice, files subtasks, waits on them and lands
                onto its own branch; an ordinary task does none of that. The two pages were
                indistinguishable, so an operator checking a plan's settings was reading a pane that
                never said which kind of task they were looking at. */}
            <Fact label="type" className="fact--type">
              <span
                title={
                  task.kind === 'plan'
                    ? 'An agent plans this with you, files the pieces for your approval, waits for ' +
                      'every one of them to settle, and comes back to review the result as a whole.'
                    : task.kind === 'debate'
                      ? 'Several agents answer this question independently, then read each other ' +
                        'under this task — the organizer — which arbitrates, reports an agreement ' +
                        'with its dissent, and asks you what happens next.'
                      : 'One thread of work, dispatched to an agent.'
                }
              >
                {kindLabel(task)}
              </span>
            </Fact>

            {/* ⛔ Lineage, and it is not a dependency. A piece of a plan does *not* depend on its
                planner — the edge points the other way — so neither list below can name it, and a
                subtask's page could say which branch it merged into without ever saying whose plan
                it belonged to. */}
            {parent && (
              <Fact label="parent" className="fact--parent">
                <button
                  type="button"
                  className="dep-link"
                  onClick={() => onOpenTask?.(parent.id)}
                  title={`Open t${parent.seq}: ${parent.title} (${statusLabel(parent)})`}
                >
                  <span className="dep-seq">t{parent.seq}</span>
                  <span className="dep-title">{taskLabel(parent)}</span>
                  <span className={`status ${statusToneFor(parent)}`} title={statusHintFor(parent)}>
                    {statusLabel(parent)}
                    {isWorking(parent) && <Working />}
                  </span>
                </button>
              </Fact>
            )}

            {/* The children this plan filed, with how each one turned out. ⚠️ The whole set, failures
                included: the resolution turn exists to deal with those, so hiding them would
                describe a different task. Folded by default so large splits stay compact; the summary
                keeps the count and status breakdown visible. */}
            {children.length > 0 && <ChildrenFact tasks={children} onOpenTask={onOpenTask} />}

            {/* ⛔ What each child is filed with, read from the same two fields the daemon resolves.
                The operator sets these on the composer's Executor row and had nowhere to check them
                afterwards — which is how a split ran on accounts nobody chose without anybody being
                able to see that it had. */}
            {pieces.length > 0 && (
              <Fact label="executors">
                <span className="piece-settings">
                  {pieces.map((row) => (
                    <span key={row.label} className="piece-setting">
                      <span className="piece-setting-label">{row.label}</span>
                      <span className="piece-setting-value">{row.value}</span>
                    </span>
                  ))}
                </span>
              </Fact>
            )}

            <Fact label="depends on" className="fact--depends">
              <DependencyEditor
                task={task}
                dependencies={dependencies}
                onOpenTask={onOpenTask}
                onChanged={refresh}
              />
            </Fact>
            {(dependents.length > 0 || blocking > 0) && (
              <Fact label="blocks" className="fact--blocks">
                <DependencyList
                  tasks={dependents}
                  fallbackCount={blocking}
                  onOpenTask={onOpenTask}
                />
              </Fact>
            )}
            {/* ⛔ What the plan filed this child with, kept apart from the pickers below: those
                show what it will run on *now*, and moving a piece rewrites them. */}
            {planned.length > 0 && (
              <Fact label="planned">
                <span
                  className="piece-settings"
                  title={`The worker and model t${parent?.seq} filed this child with`}
                >
                  {planned.map((row) => (
                    <span key={row.label} className="piece-setting">
                      <span className="piece-setting-label">{row.label}</span>
                      <span className="piece-setting-value">{row.value}</span>
                    </span>
                  ))}
                </span>
              </Fact>
            )}
            {/* The latest run stays visible beside the editable assignment for the next dispatch. */}
            {currentWorker && (
              <Fact label="cur worker" className="fact--worker-current">
                <span title={`${currentWorker.id} — the account the latest run is on`}>
                  {currentWorker.label}
                </span>
              </Fact>
            )}
            {/* ⭐ The question this whole cost model exists to answer, and the one the UI could not.
                A worker id says which account paid; only the session says whether the run continued
                from a warm prefix at 0.1·C or rebuilt one at 2.0·C. */}
            <Fact label="session" className="fact--session">
              <SessionFact runs={runs} sessions={sessions} />
            </Fact>

            {/* ⭐ Which model answered, and how hard it was told to think. Both were chosen, stored and
                metered since M3 and shown nowhere at all — the transcript knew and the operator did
                not. */}
            {currentModel && (
              <Fact label="cur model" className="fact--model-current">
                <ModelFact
                  session={liveSession ?? null}
                  ran={task.ranModel ?? runs[0]?.model ?? null}
                  ranEffort={task.ranEffort ?? lastSession?.effort ?? null}
                  requested={requestedModel}
                />
              </Fact>
            )}
            <Fact label={currentWorker || currentModel ? 'next assignment' : 'assignment'} className="fact--assignment">
              <div className="model-next">
                <WorkerModelPicker ariaLabel="Task assignment" choice={ledgerRoute}
                  label={workerModelLabel(ledgerWorkers, ledgerRoute, ledgerModel, ledgerRoute.model === '__auto__' || ledgerRoute.model === '__smart__' ? null : requestedModel.effort)}
                  workers={ledgerWorkers} optionsFor={ledgerOptions}
                  onChange={(next) => void assignment.run(next)} disabled={assignment.busy}
                  title="Save the worker and model for the next dispatch." />
                <CacheCost session={liveSession ?? null} changing="model" />
              </div>
              {task.constraints.smartRoute && (
                <div className="tbl-sub dim smart-route-rationale" title={task.constraints.smartRoute.why}>
                  <div>
                    Smart Route ({task.constraints.smartRoute.basis}): {task.constraints.smartRoute.why}
                  </div>
                  {task.constraints.smartRoute.dispatchWhy && (
                    <div className="smart-route-dispatch-why">
                      {task.constraints.smartRoute.dispatchWhy}
                    </div>
                  )}
                </div>
              )}
              {assignment.note && <p role="alert" className="compose-assign-error">{assignment.note}</p>}
            </Fact>

            {/*
              ⛔ Context and tokens are different *kinds* of number and were shown side by side with
              nothing saying so — "52k ctx" beside "1.2M tokens" reads as a contradiction until you
              know one is a level and the other a total. Context is how full the window is *right now*
              and goes down when a session compacts or rolls into a new epoch; tokens are everything
              this task has ever spent and only ever go up.
            */}
            {(() => {
              const latestEpochSession = liveSession ?? lastSession
              const epochGauge = formatEpochContextGauge(
                latestEpochSession?.contextTokens,
                detail.resolvedEpochPolicy
              )
              if (epochGauge) {
                return (
                  <Fact label="context" className="fact--context">
                    <span className="epoch-context-wrap" title={epochGauge.title}>
                      <span className="num">{epochGauge.label}</span>
                      <span className="epoch-meter" aria-hidden="true">
                        <span
                          className={`epoch-meter-fill epoch-meter-fill--${epochGauge.tone}`}
                          style={{ width: `${epochGauge.percent}%` }}
                        />
                      </span>
                    </span>
                  </Fact>
                )
              }
              return liveSession?.contextTokens ? (
                <Fact label="context" className="fact--context">
                  <span
                    className="num"
                    title={
                      'How full this session’s context window is at the moment — a level, not a total. ' +
                      'It falls when the session compacts. It is not the number below it.'
                    }
                  >
                    {tokens(liveSession.contextTokens)} in the window now
                  </span>
                </Fact>
              ) : null
            })()}
            <Fact label="epoch" className="fact--epoch">
              <span className="epoch-fact-row">
                <span className="num">Epoch {currentEpochNum}</span>
                {!['completed', 'cancelled', 'failed'].includes(task.status) && (
                  <button
                    type="button"
                    className="btn btn--ghost btn--xs"
                    disabled={
                      task.status === 'running' || activeEpoch?.status === 'rolling_out'
                    }
                    title={
                      activeEpoch?.status === 'rolling_out'
                        ? 'Wrapping up the current epoch before starting the next one.'
                        : task.status === 'running'
                          ? 'Wait for the current turn to finish before starting a new epoch.'
                          : `Start Epoch ${currentEpochNum + 1} with a fresh conversation and curated Epoch Brief.`
                    }
                    onClick={() => setEpochModalOpen(true)}
                  >
                    {activeEpoch?.status === 'rolling_out' ? 'Rolling out…' : 'New epoch…'}
                  </button>
                )}
              </span>
            </Fact>
            {/* ⛔ Settable while the task is running, and settable after it has finished — which is
                the point. Switching a task resting in `awaiting_human` to a landing policy *is* the
                decision to land it, and the same bar a first completion faced is applied again. */}
            {/* ⛔ On a conversation these two are read-only facts, not pickers, because the kind is
                what answers them — `resolveFinishPolicy` and `resolveSessionSharing` read
                `await-human` and `on` off a conversation task above the project and the fleet. A
                dropdown here would offer a choice that is not on the table, and the one write that
                *is* allowed to change the finish policy is the Commit button, which is a decision
                about this commit rather than a setting. ⚠️ The finish fact still shows a real level
                once Commit has written one — at that point it is the answer, and hiding it would
                hide what the landing is about to do. */}
            {task.kind === 'conversation' && task.finishPolicy === 'inherit' ? (
              <>
                <Fact label="landing" className="fact--landing">
                  <span title="A conversation rests after every turn and commits only when you press Commit. The project's own finish policy does not apply to it.">
                    await human — you decide, per turn
                  </span>
                </Fact>
                <Fact label="conversation" className="fact--conversation">
                  <span title="A conversation reuses its own session between turns, which is what makes each reply warm. This is part of the kind, not a setting.">
                    {SHARING_LABELS.on} — kept between turns
                  </span>
                </Fact>
              </>
            ) : (
              <>
                {/* ⚠️ Three tiers resolve into one answer — task, then project, then fleet — and
                    `inherit` is a real value rather than a blank. A task set to inherit follows its
                    project as the project changes; one set explicitly to the same value does not.
                    ⛔ The answer from the daemon is what lands in state, never the value that was
                    clicked, and here that matters twice over: choosing a landing policy on a
                    finished task also *lands* it, and the attempt can be refused. Hence
                    `successNote` — a control that painted itself green while the push was rejected
                    would be the worst kind of lie this app could tell. */}
                <Fact label="landing" className="fact--landing">
                  <TaskSettingPicker
                    choice={finishChoice(
                      task,
                      detail.inheritedFinish,
                      // ⛔ The ladder answers to where this task's work sits: on the trunk the merge
                      // and pull-request levels are not offered (t583). See `finishChoice`.
                      effectiveWorkspaceMode(task.workspaceMode, detail.inheritedWorkspaceMode)
                    )}
                    ariaLabel="Finish policy"
                    title="What happens to this task's work when it is done."
                    save={(value) =>
                      rpc('task.setFinishPolicy', {
                        id: task.id,
                        finishPolicy: value as FinishPolicyChoice
                      })
                    }
                    successNote={(result) =>
                      result.landed ? 'landed' : result.reason ? `not landed — ${result.reason}` : null
                    }
                    onChanged={refresh}
                  />
                </Fact>
                {/* ⚠️ Next to `finish` because they are the same shape of decision — three tiers, `inherit`
                    a real value, changeable at any time — and an operator who has learnt one has learnt
                    the other. ⛔ Unlike `finish`, this one only records: a task already talking in a
                    conversation is never moved out of it — acting on this one would mean moving a
                    running agent out of the conversation it is mid-thought in, which is the single
                    thing sharing must never do. It applies from the next run. ⚠️ The saving is real
                    and measured, and so is the disclosure the tooltip makes: an agent joining a
                    conversation sees everything said in it. */}
                <Fact label="conversation" className="fact--conversation">
                  <TaskSettingPicker
                    choice={sharingChoice(task, detail.inheritedSharing)}
                    ariaLabel="Session sharing"
                    title={
                      'Whether this task may continue in a conversation another task in this ' +
                      'project has already been having. Cheaper — a cold start rebuilt 41,542 ' +
                      'tokens of prefix that a reused one read back for 65 — but the agent sees ' +
                      'everything said in that conversation.'
                    }
                    save={(value) =>
                      rpc('task.setSessionSharing', {
                        id: task.id,
                        sessionSharing: value as SessionSharingChoice
                      })
                    }
                    onChanged={refresh}
                  />
                </Fact>
              </>
            )}
            {/* ⭐ Where the agent works. A choice only until the task first runs: after that its
                work is on a branch or on the target, and neither can be moved by changing this. */}
            {task.projectId && (
              <Fact label="workspace" className="fact--workspace">
                {detail.runs.some((r) => r.kind === 'work') ? (
                  workspace ? (
                    <span
                      className="mono"
                      title={`${workspace} (${workspaceChoice(task, detail.inheritedWorkspaceMode).displayLabel} — workspace mode is fixed after the first run.)`}
                    >
                      {workspace}
                    </span>
                  ) : (
                    <span title="Workspace mode is fixed after the first run.">{workspaceChoice(task, detail.inheritedWorkspaceMode).displayLabel}</span>
                  )
                ) : <TaskSettingPicker
                  choice={workspaceChoice(task, detail.inheritedWorkspaceMode)}
                  ariaLabel="Workspace mode"
                  title={
                    'Worktree: a pooled checkout on a branch of its own, landed by the finish policy. ' +
                    'Trunk: the project checkout itself, committing straight onto the landing target ' +
                    '— for work that is trunk work, like pulling and resolving a conflict. Fixed once ' +
                    'the task has run.'
                  }
                  disabled={detail.runs.some((r) => r.kind === 'work')}
                  save={(value) =>
                    rpc('task.setWorkspaceMode', { id: task.id, workspaceMode: value as WorkspaceModeChoice })
                  }
                  onChanged={refresh}
                />}
              </Fact>
            )}
            {/* ⛔ Third of the same shape, and it belongs beside the other two: three tiers,
                `inherit` a real value, effective on the next run. ⚠️ It is not a care setting -
                an autonomous agent still stops to ask when a decision changes what it builds. */}
            <Fact label="completion" className="fact--completion">
              <TaskSettingPicker
                choice={completionChoice(task, detail.inheritedCompletion)}
                ariaLabel="Completion mode"
                title={
                  'How far the agent goes before it stops. Running to the end is the default and ' +
                  'does not stop it asking you a question when one changes what it builds; ' +
                  'checking in makes it report at each phase boundary and wait. Takes effect on ' +
                  'the next run.'
                }
                save={(value) =>
                  rpc('task.setCompletionMode', {
                    id: task.id,
                    completionMode: value as CompletionModeChoice
                  })
                }
                onChanged={refresh}
              />
            </Fact>
            {/* ⛔ Beside the other three because it is the same shape of decision and the same
                promise: `inherit` is a real value, and the control records a preference rather than
                doing anything. ⚠️ Unlike the three above it does **not** wait for the next run —
                the cache clock re-reads it on its next tick, so switching a long-running task on
                can schedule a compaction into the conversation it is already having, within 10s,
                if the clock works out that one is worth its tokens.
                ⛔ It is a permission, not an instruction: `on` lets the clock reach the moves that
                can compact, and the clock still has to agree this one buys something.
                ⛔ `capable === false` is *shown*, disabled, not hidden — a control quietly missing
                on Codex or Antigravity is indistinguishable from a bug, and one present but
                silently inert is worse. ⚠️ `=== false`, not `!capable`: undefined means an older
                daemon that does not send the field, and disabling a working control because the
                answer is missing is the worse of the two mistakes. Nothing here branches on an
                adapter name; the daemon read `capabilities.manualCompact` and sent the answer. */}
            <Fact label="context policy" className="fact--compaction">
              <div className="epoch-policy-cell">
                <TaskSettingPicker
                  choice={epochStrategyChoice(task, detail.inheritedEpochPolicy)}
                  ariaLabel="Context policy"
                  title="Choose whether this task rolls out into fresh Epochs, compacts in place, or never compacts/rolls out."
                  save={(value) =>
                    rpc('task.setEpochPolicy', {
                      id: task.id,
                      policy: {
                        ...(task.epochPolicy ?? {}),
                        strategy: value as EpochStrategyChoice
                      }
                    })
                  }
                  onChanged={refresh}
                />
                {detail.resolvedEpochPolicy?.strategy === 'compact' &&
                  detail.compactionCapable === false && (
                    <span className="dim epoch-policy-hint">
                      This adapter does not declare manual compaction.
                    </span>
                  )}
                {(detail.resolvedEpochPolicy?.strategy === 'epoch' ||
                  Boolean(task.epochPolicy)) && (
                  <EpochConfigDisclosure
                    task={task}
                    resolved={detail.resolvedEpochPolicy}
                    onChanged={refresh}
                  />
                )}
              </div>
            </Fact>
            <Fact label="objective" className="fact--objective">
              <TaskSettingPicker
                choice={objectiveChoice(task.objective, detail.inheritedObjective)}
                ariaLabel="Optimization objective"
                title="Optimization objective (cost, velocity, quality) for this task's next run."
                save={(value) =>
                  rpc('task.setObjective', { id: task.id, objective: value as ObjectiveChoice })
                }
                onChanged={refresh}
              />
            </Fact>
            <Fact label="priority" className="fact--priority">
              <TaskSettingPicker
                choice={priorityChoice(task)}
                ariaLabel="Priority"
                title="Priority orders the queue: P0 runs before P1, P2, P3."
                save={(value) =>
                  rpc('task.setPriority', {
                    id: task.id,
                    priority: value as 'P0' | 'P1' | 'P2' | 'P3'
                  })
                }
                onChanged={refresh}
              />
            </Fact>
            <Fact label="created" className="fact--created">{when(task.createdAt)}</Fact>
            {/* ⭐ The schedule can be cancelled from where it is shown (t759). A blocked task can
                carry one too — prerequisites outrank the clock — and would still wait for it after
                its edges clear, so it is offered there as well. */}
            {hasPendingSchedule(task, now) && task.notBefore && (
              <Fact label="scheduled">
                <span title={new Date(task.notBefore).toLocaleString()}>
                  {task.notBefore > now
                    ? `in ${duration(task.notBefore - now)} (${when(task.notBefore)})`
                    : when(task.notBefore)}
                </span>
                <button
                  type="button"
                  className="task-start-now"
                  title={
                    task.status === 'blocked'
                      ? 'Cancel the start time. It still waits for its prerequisites, then runs at once.'
                      : 'Cancel the start time and queue this task now.'
                  }
                  onClick={() => void startNow()}
                >
                  Start now
                </button>
              </Fact>
            )}
            {task.firstRunAt && <Fact label="started" className="fact--started">{when(task.firstRunAt)}</Fact>}
            {/* ⛔ Two numbers, because they answer two questions and only one of them is about the
                agent. `took` is the time an agent was actually working — dispatch, routing and the
                CLI's start-up included, queueing and every minute spent waiting on you excluded.
                `elapsed` is the span the task existed inside, and the gap between them is exactly the
                time nobody was working. Showing only the second is what this pane used to do, and it
                is the reading that made per-agent durations useless. */}
            <Fact label="took" className="fact--took">
              <span className="num" title={activeTimeTitle(task, now)}>
                {activeTime(task, now)} of agent time
              </span>
            </Fact>
            {task.firstRunAt && (
              <Fact label="elapsed" className="fact--elapsed">
                <span
                  className="num dim"
                  title={
                    'First dispatch to last stop, wall-clock. Larger than the agent time above by ' +
                    'however long this task spent queued, held, parked on a quota window, or waiting ' +
                    'for a person.'
                  }
                >
                  {elapsed(task, now)}
                </span>
              </Fact>
            )}
            {/* ⛔ Sits under the two durations because that is where it will be read: an operator
                who has just noticed a "took" that cannot be true is looking at exactly these rows.
                ⚠️ Deliberately not a delete and not a hide — the task keeps its thread, its runs and
                its price, and only the fleet-wide aggregates stop counting it. */}
            <Fact label="statistics" className="fact--statistics">
              <StatsExclusionToggle task={task} onChanged={refresh} />
            </Fact>
            {/* ⛔ Money over tokens, and the money first. The two are different measurements of
                the same work — the price is this task's share of the account's own window, the
                token count is metered from the agent's transcript — and docs/cost-model.md §5 is
                explicit that they are never reconciled. Both are shown; neither is derived from the
                other; the tooltip on each says which it is.

                ⚠️ **A row each, not a number with a footnote.** The token total used to hang under the
                price as a `price-sub` caption, which read as an annotation *of* the price — the one
                reading §5 forbids. Two labelled rows in the same ledger as every other fact say what
                they are on their own, and the label carries the unit so the value stays a number. */}
            <Fact label="price" className="fact--price">
              <Money
                usd={task.budget.spentUsd}
                estimated={task.budget.spentUsdEstimated}
                partial={task.budget.spentUsdPartial}
                title={taskPriceTitle(task.budget)}
              />
            </Fact>
            <Fact label="tokens" className="fact--tokens">
              <span
                className="num"
                title={
                  'Everything every run of this task has spent — input, output and cache, summed from ' +
                  'the agent’s own transcript. A total, so it only ever grows, and much larger than ' +
                  'the context above because every turn re-reads the whole window.'
                }
              >
                {tokens(task.budget.spentTokens || null)}
              </span>
            </Fact>
            {workspace && !(task.projectId && detail.runs.some((r) => r.kind === 'work')) && (
              <Fact label="directory" className="fact--directory">
                <span className="mono" title={workspace}>
                  {workspace}
                </span>
              </Fact>
            )}
            {task.branch && (
              <Fact label="branch" className="fact--branch">
                <span className="mono">{task.branch}</span>
              </Fact>
            )}
            {/* t903: offered on every task of a project whose fork is home; the preview says when
                there is nothing of this task's to send. */}
            {detail.upstreamRemote && (
              <Fact label="upstream" className="fact--upstream">
                <ProposeUpstream task={task} upstreamRemote={detail.upstreamRemote} onDone={() => void refresh()} />
              </Fact>
            )}
            <Fact label="mandate" className="fact--mandate">
              {task.mandate.allowed.join(', ')} · depth {task.lineageDepth}/
              {task.mandate.maxLineageDepth}
            </Fact>
          </div>

          {/* ⛔ A zero-height sticky mount, right after the ledger box, so the peek pins to the top of
              the column and takes no room in it. The peek itself decides nothing about scrolling —
              `useScrolledPast` on the two boxes above does — and is drawn only once the ledger has
              gone off the top. */}
          <div className="ledger-peek-mount" aria-live="off">
            {pastLedger && (
              <LedgerPeek
                task={task}
                now={now}
                latest={latestRun}
                sessions={sessions}
                fleet={fleet}
                onJumpToLedger={() => jumpTo(ledgerBox)}
                onJumpToRun={() => {
                  if (timelineDetailsRef.current) timelineDetailsRef.current.open = true
                  jumpTo(timelineBox)
                }}
              />
            )}
          </div>

          {/* ⛔ In the status pane, outside the collapsed `DiffPanel` (and folded by default itself),
              so markdown deliverables and branch changes sit beside the thread without crowding it. */}
          <TaskArtifacts taskId={task.id} artifacts={artifacts} />

          {/* ⛔ **Wherever there is a change, not only at the gate.** Drawn on `awaiting_human`
              alone, the diff disappeared the second a task finished — which is exactly when somebody
              opening the thread wants to know what it did. `resolveRange`'s first level is the
              recorded commits, which outlive the branch. */}
          {hasDiffTarget && (
            <DiffPanel
              taskId={task.id}
              updatedAt={task.updatedAt}
              atGate={task.status === 'awaiting_human'}
              summaryState={diffState}
              hideArtifacts
            />
          )}

          {commits.length > 0 && <CommitsBox taskId={task.id} commits={commits} />}

          <QualityReviewBox task={task} reviews={reviews} refresh={refresh} />
          <ManualReviewBox task={task} reviews={manualReviews} refresh={refresh} />

          {timeline.length > 0 && (
            <SideTimeline count={timeline.length} detailsRef={setTimelineRef}>
              {timeline.map((item, idx) =>
                item.kind === 'run' ? (
                  <RunRow
                    key={item.run.id}
                    index={idx + 1}
                    run={item.run}
                    sessions={sessions}
                    fleet={fleet}
                    now={item.run.endedAt ? timelineNow : now}
                    epochNum={item.run.epochId ? epochNumById.get(item.run.epochId) : undefined}
                  />
                ) : item.kind === 'compaction' ? (
                  <CompactionRow
                    key={`compact-${item.compaction.id}`}
                    index={idx + 1}
                    compaction={item.compaction}
                    superseded={superseded.has(item.compaction.id)}
                    sessions={sessions}
                    fleet={fleet}
                    now={item.compaction.landedAt ? timelineNow : now}
                  />
                ) : (
                  <ReviewRow
                    key={`review-${item.review.id}`}
                    index={idx + 1}
                    review={item.review}
                    runs={runs}
                    fleet={fleet}
                    now={item.review.status === 'pending' ? now : timelineNow}
                    refresh={refresh}
                  />
                )
              )}
            </SideTimeline>
          )}
        </aside>
        {side === 'scratchpad' && hasScratchpad && (
          <aside className="detail-side detail-side--scratchpad" aria-label="Scratchpad">
            {scratchpad}
          </aside>
        )}
      </div>
      {epochModalOpen && (
        <EpochRolloutModal
          task={task}
          currentEpochNum={currentEpochNum}
          resolvedPolicy={detail.resolvedEpochPolicy}
          latestSession={liveSession ?? lastSession}
          now={now}
          onClose={() => setEpochModalOpen(false)}
          onRolledOut={async () => {
            setEpochModalOpen(false)
            await refresh()
          }}
        />
      )}
    </section>
  )
}

/**
 * Everything said on this task, and what is being said right now, in one place.
 *
 * ⛔ **The live output is inside the thread, not below it.** It used to be its own bordered pane
 * under the messages, on the argument that a window onto a running process is not part of the
 * record and mixing the two would make the record unreadable. The argument was right about the data
 * and wrong about the reading: what an agent is saying *now* is the continuation of what it said a
 * minute ago, and putting them in two boxes meant following one conversation by moving your eyes
 * between two of them — while the composer for replying sat below both, further from the words it
 * was answering.
 *
 * ⚠️ It is still **not stored**. The live bubble is replaced by the agent's real message when the
 * run ends; nothing here is written to `task_messages`. Marked as live for exactly that reason —
 * text that will be replaced must not look like text that has been kept.
 */
/**
 * One image that is already on a message.
 *
 * ⛔ Fetched through `attachment.read` rather than pointed at by a `file://` URL. The renderer runs
 * with no filesystem access to the daemon's data directory — deliberately, and it is a different
 * machine's directory the moment anything is remote — so a path here would render as a broken image
 * with nothing to say about why.
 *
 * ⚠️ The bytes are stored on disk and the row is not. A thumbnail that will not load is a fact
 * worth showing: the prompt the agent received still names that path, and if the file has gone the
 * agent could not open it either.
 */
function MessageImage({ attachment }: { attachment: Attachment }): React.JSX.Element {
  const [src, setSrc] = useState<string | null>(null)
  const [failed, setFailed] = useState(false)
  useEffect(() => {
    let live = true
    void rpc('attachment.read', { id: attachment.id })
      .then((r) => {
        if (live) setSrc(`data:${r.attachment.mediaType};base64,${r.dataBase64}`)
      })
      .catch(() => {
        if (live) setFailed(true)
      })
    return () => {
      live = false
    }
  }, [attachment.id])
  if (failed) {
    return <span className="dim">an image that is no longer on disk ({attachment.file})</span>
  }
  return src ? (
    <img className="msg-image" src={src} alt="" title={attachment.file} />
  ) : (
    <span className="dim">loading an image…</span>
  )
}

/**
 * One message's text, set as what its author wrote.
 *
 * ⛔ **Two readings, and which one a message gets is decided by who wrote it.** An agent's reply and
 * this codebase's own system lines are *authored in markdown* — a CLI's house style on one side,
 * `**not pushed**` and `⚠️ …` on the other — and t369's thread printed both of them raw, asterisks
 * and all (reported 2026-09-11). Those get `Markdown`. A **person's** typed message does not: they
 * typed characters into a box, they can see exactly what they sent, and silently reinterpreting a
 * `*` they meant literally is a change to somebody's own words. Theirs keeps the inline-code
 * reading it has always had, which is the one thing a thread has always rendered.
 *
 * ⚠️ `.msg-text` is `white-space: pre-wrap`, so on the plain path every run has to be emitted as a
 * plain string — a wrapper element around the plain runs would be harmless, but the fenced ones must
 * not swallow the whitespace either side of them, which is what carries the line breaks the daemon
 * wrote.
 */
function MessageCopyButton({ text }: { text: string }): React.JSX.Element {
  const [copied, setCopied] = useState(false)
  return (
    <button
      type="button"
      className="msg-action-btn"
      title={copied ? 'Copied' : 'Copy message'}
      aria-label={copied ? 'Copied' : 'Copy message'}
      onClick={() => {
        void navigator.clipboard.writeText(text).then(() => {
          setCopied(true)
          setTimeout(() => setCopied(false), 1800)
        })
      }}
    >
      {copied ? <CheckIcon size={12} /> : <CopyIcon size={12} />}
    </button>
  )
}

function MessageText({
  text,
  markdown = false,
  foldable = false,
  onOpenFile
}: {
  text: string
  markdown?: boolean
  /** An agent's reply, which is posted whole since t734 and folds past `COLLAPSE_AFTER_LINES`. */
  foldable?: boolean
  onOpenFile?: (path: string) => void
}): React.JSX.Element {
  if (markdown && foldable) return <FoldedMarkdown text={text} onOpenFile={onOpenFile} />
  if (markdown) return <Markdown text={text} onOpenFile={onOpenFile} />
  // ⚠️ Stripped here as well as where the daemon writes: a thread written before 2026-09-11 holds
  // check output with vitest's colour codes in it, and a person reading it now should not.
  return (
    <>
      {codeSpans(stripAnsi(text)).map((span, i) =>
        span.code ? (
          <code className="msg-code" key={i}>
            {span.text}
          </code>
        ) : (
          <Fragment key={i}>{span.text}</Fragment>
        )
      )}
    </>
  )
}

const LiveActivityDisclosure = memo(function LiveActivityDisclosure({
  lines,
  stepLabel,
  working,
  evictedCount
}: {
  lines: ActivityLine[]
  stepLabel: string
  working: boolean
  evictedCount: number
}): React.JSX.Element {
  return (
    <details className="msg-chip-disclosure msg-live-disclosure">
      <summary>
        <ChevronDownIcon size={11} className="disclosure-chevron" />
        <SparkleIcon size={12} className="activity-disclosure-sparkle" />
        <span>{stepLabel}</span>
        {working && <Working />}
      </summary>
      <div className="msg-live-disclosure-body">
        {evictedCount > 0 && (
          <span className="msg-live-evicted dim">
            … {evictedCount} earlier {evictedCount === 1 ? 'step' : 'steps'} omitted (showing latest {lines.length})
          </span>
        )}
        {lines.map((line, i) => (
          <span
            key={`${line.ts}-${i}`}
            className="msg-live-line"
            title={new Date(line.ts).toLocaleString()}
          >
            {line.text}
          </span>
        ))}
      </div>
    </details>
  )
})

function formatFoldSpan(startTs?: number, endTs?: number): string | null {
  if (startTs === undefined) return null
  if (endTs === undefined || startTs === endTs) return when(startTs)
  return `${when(startTs)} – ${when(endTs)}`
}

export function EpochBriefBody({
  detail,
  onOpenFile
}: {
  detail: string
  onOpenFile?: (path: string) => void
}): React.JSX.Element {
  return (
    <div className="epoch-divider-brief-body">
      <Markdown text={detail} onOpenFile={onOpenFile} />
    </div>
  )
}

// The ledger clock belongs to TaskThread; its ticks must not reparse every old markdown message.
// Messages, runs and activity change by reference when the thread really does need a new render.
export const Thread = memo(function Thread({
  messages,
  runs,
  activity,
  activityCount,
  live,
  landing,
  landingProgress,
  now,
  working,
  onOpenFile
}: {
  messages: TaskMessage[]
  runs: Run[]
  activity: ActivityLine[]
  activityCount?: number
  live: boolean
  landing: boolean
  landingProgress?: LandingProgress
  now?: number
  /** False once the turn has ended with the run still open: the tail is kept, its animation is not (t950). */
  working: boolean
  onOpenFile?: (path: string) => void
}): React.JSX.Element {
  /**
   * ⛔ **`live` alone.** This was `live || activity.length > 0`, and the tail is not cleared when a
   * run ends — only when the *next* attempt starts, via `reset`. So a completed task went on drawing
   * a bubble captioned "replaced when the run ends" beside a status reading `completed`, forever.
   * The tail is a window onto a running process; when nothing is running there is nothing to look
   * through, and what the agent actually recorded is already in the messages above.
   */
  const showLive = live
  const liveRun = showLive ? runs.find((r) => !r.endedAt) : undefined
  const lastActivity = activity[activity.length - 1]
  const liveTimestamp = lastActivity?.ts ?? liveRun?.startedAt
  const liveElapsed = liveRun && now !== undefined
    ? duration(Math.max(0, now - liveRun.startedAt), 'minute')
    : null
  const [expandedFolds, setExpandedFolds] = useState<Set<string>>(() => new Set())
  const [revealedCounts, setRevealedCounts] = useState<Map<string, number>>(() => new Map())
  const [openDetails, setOpenDetails] = useState<Set<number>>(() => new Set())
  const [openActivity, setOpenActivity] = useState<Set<string>>(() => new Set())
  const [openEpochBriefs, setOpenEpochBriefs] = useState<Set<number>>(() => new Set())

  const items = useMemo(
    () => buildThreadItems(messages, activity, showLive, landing, liveRun?.startedAt),
    [messages, activity, showLive, landing, liveRun?.startedAt]
  )
  const activityItems = useMemo(
    () => items.filter((it): it is Extract<ThreadItem, { kind: 'activity' }> => it.kind === 'activity'),
    [items]
  )
  const hasPriorActivityChunk = activityItems.some((it) => !it.isLiveTail && it.lines.length > 0)
  const firstNonEmptyActivityId = activityItems.find((it) => it.lines.length > 0)?.id ?? null
  // Compare against the full buffered `activity.length` rather than rendered chunks so lines
  // intentionally skipped before a mid-run agent/system message are not reported as evicted.
  const evictedSteps = Math.max(0, (activityCount ?? 0) - activity.length)
  const visibleMessages = useMemo(
    () =>
      items
        .filter((it): it is Extract<ThreadItem, { kind: 'message' }> => it.kind === 'message')
        .map((it) => it.message),
    [items]
  )
  const runsById = useMemo(() => new Map(runs.map((r) => [r.id, r])), [runs])
  // ⛔ Computed once for the thread over the full message list, not per bubble or only visible
  // slices: folding earlier epochs/turns must never move a prompt chip or step disclosure.
  const anchors = useMemo(() => promptAnchors(visibleMessages, runs), [visibleMessages, runs])
  const anchoredRunIds = useMemo(() => new Set(anchors.values()), [anchors])
  // One run's folded step disclosure attaches to at most one bubble, never every message with that runId.
  const activityAnchors = useMemo(() => runActivityAnchors(visibleMessages, runs), [visibleMessages, runs])
  const segments = useMemo(
    () => foldThreadItems(items, { expandedKeys: expandedFolds, revealedCounts }),
    [items, expandedFolds, revealedCounts]
  )
  const foldSegments = useMemo(
    () => segments.filter((seg): seg is Extract<typeof seg, { kind: 'fold' }> => seg.kind === 'fold'),
    [segments]
  )
  const firstFoldKey = foldSegments[0]?.key ?? null
  const expandFold = useCallback((key: string) => {
    setExpandedFolds((prev) => {
      if (prev.has(key)) return prev
      const next = new Set(prev)
      next.add(key)
      return next
    })
  }, [])
  const expandFoldStep = useCallback((key: string, step: number) => {
    setRevealedCounts((prev) => {
      const next = new Map(prev)
      next.set(key, (prev.get(key) ?? 0) + step)
      return next
    })
  }, [])
  const expandAllFolds = useCallback(() => {
    setExpandedFolds((prev) => {
      const next = new Set(prev)
      for (const seg of foldSegments) next.add(seg.key)
      return next
    })
  }, [foldSegments])
  const toggleSetId = <K,>(setter: React.Dispatch<React.SetStateAction<Set<K>>>, id: K, isOpen: boolean) => {
    setter((prev) => {
      if (isOpen === prev.has(id)) return prev
      const next = new Set(prev)
      if (isOpen) next.add(id)
      else next.delete(id)
      return next
    })
  }

  const renderItem = (item: ThreadItem): React.JSX.Element | null => {
    if (item.kind === 'message') {
      const m = item.message
      if (m.event === 'epoch.rolled_over') {
        const briefOpen = openEpochBriefs.has(m.id)
        return (
          <div key={m.id} className="epoch-divider" role="separator">
            <div className="epoch-divider-head">
              <span className="epoch-divider-line" aria-hidden="true" />
              <span className="epoch-divider-badge">{m.text}</span>
              <span className="msg-when" title={new Date(m.ts).toLocaleString()}>
                {when(m.ts)}
              </span>
              <span className="epoch-divider-line" aria-hidden="true" />
            </div>
            {m.detail && (
              <details
                className="epoch-divider-brief"
                onToggle={(e) => toggleSetId(setOpenEpochBriefs, m.id, e.currentTarget.open)}
              >
                <summary>Epoch brief</summary>
                {briefOpen && <EpochBriefBody detail={m.detail} onOpenFile={onOpenFile} />}
              </details>
            )}
          </div>
        )
      }
      // The run whose prompt hangs under *this* bubble — the request that caused it, which is
      // almost never a message the run itself wrote. See `promptAnchors`.
      const anchoredRunId = anchors.get(m.id)
      const anchoredRun = anchoredRunId !== undefined ? runsById.get(anchoredRunId) : undefined
      const activityRun = activityAnchors.get(m.id)
      const activityOpen = activityRun !== undefined && openActivity.has(activityRun.id)
      const detailOpen = openDetails.has(m.id)
      return (
        <div key={m.id} className={`msg msg--${m.role} msg--${bubbleSide(m.role)}`}>
          {/* ⛔ The bubble holds the words and nothing else; its clock, prompt chip and detail
              sit in the meta line *under* it, on the same side (t374 took the clock out of the
              bubble; t378 put it back below, which is where it was meant to go). */}
          <div className="msg-body">
            <div className="msg-bubble">
              <div className="msg-text">
                {activityRun?.activity && activityRun.activity.length > 0 && (
                  <details
                    className="msg-chip-disclosure"
                    onToggle={(e) => toggleSetId(setOpenActivity, activityRun.id, e.currentTarget.open)}
                  >
                    <summary>
                      <ChevronDownIcon size={11} className="disclosure-chevron" />
                      <SparkleIcon size={12} className="activity-disclosure-sparkle" />
                      <span>{activityRun.activity.length} step{activityRun.activity.length === 1 ? '' : 's'}</span>
                    </summary>
                    {activityOpen && (
                      <ActivityDisclosure
                        activity={activityRun.activity}
                        label="Intermediate activity"
                        defaultOpen
                      />
                    )}
                  </details>
                )}
                {/* ⛔ The backticks were being printed, and then so was everything else. Every message
                    this codebase writes names refs, branches, shas and files in them — *"Landed as
                    `98f200ab` onto `main`"* — and an agent's reply is written in markdown throughout.
                    ⚠️ Agent, controller and system text is read as markdown; a person's own is not.
                    See `MessageText`. */}
                {/* ⛔ The chip comes from the message's `event`, never from its text (t704): the
                    text is exactly what the person typed after the command. */}
                {m.role === 'human' && commandForEvent(m.event) && (
                  <span className="msg-command-chip" title={commandForEvent(m.event)!.detail}>
                    {commandForEvent(m.event)!.label}
                  </span>
                )}
                <MessageText text={m.text} markdown={m.role !== 'human'} foldable={m.role === 'agent'} onOpenFile={onOpenFile} />
                {m.attachments.length > 0 && (
                  <span className="msg-images">
                    {m.attachments.map((a) =>
                      a.kind === 'image' ? (
                        <MessageImage key={a.id} attachment={a} />
                      ) : (
                        <span className="chip" key={a.id} title={a.file}>
                          {a.kind === 'folder' ? 'Folder: ' : 'File: '}{a.file}
                        </span>
                      )
                    )}
                  </span>
                )}
              </div>
            </div>
            {/* The meta line under the bubble: when it was said (bare time today, dated otherwise,
                the full stamp on hover), the prompt this message *produced* as a `📋 1,475` chip —
                on the request that caused the run, so it sits with the sender (see
                `promptAnchors`) — and ⓘ for the detail a short system line keeps behind it. */}
            <div className="msg-meta">
              <span className="msg-when" title={new Date(m.ts).toLocaleString()}>{when(m.ts)}</span>
              {m.queued && m.deliveredAt === null && (
                <span
                  className="msg-queued"
                  title="Queued — waits until the active turn finishes before delivering"
                >
                  Queued
                </span>
              )}
              {m.text.trim().length > 0 && <MessageCopyButton text={m.text} />}
              {anchoredRun?.prompt && (
                <PromptChip prompt={anchoredRun.prompt} title="The prompt this message produced" />
              )}
              {m.detail && (
                <details
                  className="msg-detail"
                  onToggle={(e) => toggleSetId(setOpenDetails, m.id, e.currentTarget.open)}
                >
                  <summary title="Show details" aria-label="Show details">
                    <InfoIcon size={12} />
                  </summary>
                  {detailOpen && (
                    <div><MessageText text={m.detail} markdown onOpenFile={onOpenFile} /></div>
                  )}
                </details>
              )}
            </div>
          </div>
        </div>
      )
    }

    const lastLine = item.lines.length > 0 ? item.lines[item.lines.length - 1] : null
    if (landing && item.lines.length === 0) return null
    const chunkEvicted = item.id === firstNonEmptyActivityId ? evictedSteps : 0
    const stepCount = item.lines.length + chunkEvicted
    const stepLabel = item.isLiveTail && working
      ? `Agent is working in ${stepCount} ${stepCount === 1 ? 'step' : 'steps'}…`
      : `${stepCount} ${stepCount === 1 ? 'step' : 'steps'}`
    const showUnanchoredPrompt = Boolean(item.isLiveTail && liveRun?.prompt && !anchoredRunIds.has(liveRun.id))
    return (
      <div key={item.id} className="msg msg--agent msg--left msg--live">
        <div className="msg-body">
          <div className="msg-bubble">
            <span className="msg-text">
              {item.lines.length === 0 ? (
                <span className="msg-live-status dim">
                  <SparkleIcon size={12} className="msg-live-sparkle" />
                  <span>
                    {landing
                      ? 'Landing — rebasing, verifying and merging…'
                      : item.isLiveTail && hasPriorActivityChunk
                        ? 'Continuing…'
                        : 'Thinking…'}
                  </span>
                  {item.isLiveTail && working && <Working />}
                </span>
              ) : (
                <LiveActivityDisclosure
                  lines={item.lines}
                  stepLabel={stepLabel}
                  working={item.isLiveTail && working}
                  evictedCount={chunkEvicted}
                />
              )}
            </span>
          </div>
          {item.isLiveTail ? (
            (liveTimestamp !== undefined || showUnanchoredPrompt) && (
              <div className="msg-meta">
                {liveTimestamp !== undefined && (
                  <span className="msg-when">
                    {lastActivity ? 'Last activity ' : 'Started '}
                    <time
                      dateTime={new Date(liveTimestamp).toISOString()}
                      title={new Date(liveTimestamp).toLocaleString()}
                    >{when(liveTimestamp)}</time>
                    {liveElapsed && ` · ${liveElapsed} elapsed`}
                  </span>
                )}
                {showUnanchoredPrompt && liveRun?.prompt && (
                  <PromptChip prompt={liveRun.prompt} />
                )}
              </div>
            )
          ) : (
            lastLine && (
              <div className="msg-meta">
                <span className="msg-when" title={new Date(lastLine.ts).toLocaleString()}>
                  {when(lastLine.ts)}
                </span>
              </div>
            )
          )}
        </div>
      </div>
    )
  }

  return (
    <div className="thread thread--task">
      {items.length === 0 && (
        <p className="dim">Nothing has been said on this task yet.</p>
      )}
      {segments.map((seg) => {
        if (seg.kind === 'items') {
          return <Fragment key={seg.key}>{seg.items.map(renderItem)}</Fragment>
        }
        const span = formatFoldSpan(seg.startTs, seg.endTs)
        const showStep = seg.messageCount > EXPAND_STEP_MESSAGES
        const showExpandAll = foldSegments.length > 1 && seg.key === firstFoldKey
        return (
          <div key={seg.key} className="thread-fold" role="region" aria-label={seg.label}>
            <button
              type="button"
              className="thread-fold-btn"
              aria-expanded={false}
              onClick={() => expandFold(seg.key)}
              title={`Click to expand ${seg.messageCount} folded ${seg.messageCount === 1 ? 'message' : 'messages'}`}
            >
              <ChevronDownIcon size={12} className="thread-fold-chevron" />
              <span className="thread-fold-label">{seg.label}</span>
              {span && <span className="thread-fold-span dim">{span}</span>}
              <span className="thread-fold-cta">Click to expand</span>
            </button>
            {(showStep || showExpandAll) && (
              <span className="thread-fold-actions">
                {showStep && (
                  <button
                    type="button"
                    className="btn btn--xs btn--ghost"
                    onClick={() => expandFoldStep(seg.key, EXPAND_STEP_MESSAGES)}
                  >
                    Show {EXPAND_STEP_MESSAGES} more
                  </button>
                )}
                {showExpandAll && (
                  <button
                    type="button"
                    className="btn btn--xs btn--ghost"
                    onClick={expandAllFolds}
                  >
                    Expand all ({foldSegments.length})
                  </button>
                )}
              </span>
            )}
          </div>
        )
      })}
      {landing && (
        <div className="msg msg--system msg--left msg--live msg--landing">
          <div className="msg-body">
            <div className="msg-bubble">
              <span className="msg-text">
                <span className="msg-live-status dim">
                  <SparkleIcon size={12} className="msg-live-sparkle" />
                  <span>{formatLandingProgress(landingProgress, now)}</span>
                  <Working />
                </span>
              </span>
            </div>
          </div>
        </div>
      )}
    </div>
  )
})

/** Statuses where a prerequisite would change nothing, so the control that adds one is not drawn. */
const FINISHED_FOR_GOOD = new Set<Task['status']>(['completed', 'cancelled', 'failed'])

/**
 * The prerequisites of *this* task, and the two ways to change them.
 *
 * ⛔ In the ledger beside `blocks`, not in the composer. An edge is a fact about the task in the same
 * sense its worker and its model are, and all three are now editable in the place they are read —
 * the pattern the worker picker established. What the composer is for is saying something to the agent.
 *
 * ⚠️ Every change is a round trip that can be refused: a cycle, a task somebody deleted between this
 * pane loading and the click. The refusal is shown here rather than swallowed, because the list not
 * changing is not, by itself, an explanation.
 */
function DependencyEditor({
  task,
  dependencies,
  onOpenTask,
  onChanged
}: {
  task: Task
  dependencies: Task[]
  onOpenTask?: (taskId: string) => void
  onChanged: () => Promise<void>
}): React.JSX.Element {
  const { tasks: all, reload } = useTaskCandidates()
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const change = async (method: 'task.addDependency' | 'task.removeDependency', dependsOn: string) => {
    setBusy(true)
    setError(null)
    try {
      await rpc(method, { id: task.id, dependsOn })
      await onChanged()
      // ⚠️ The candidate list too. Adding an edge makes every task that now reaches this one through
      // it an illegal next choice, and a stale list would keep offering them.
      await reload()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const candidates = candidatesFor(all, task.id, task.dependsOn)

  return (
    <>
      <DependencyList
        tasks={dependencies}
        fallbackIds={task.dependsOn}
        onOpenTask={onOpenTask}
        onRemove={(id) => void change('task.removeDependency', id)}
        busy={busy}
      />
      {!FINISHED_FOR_GOOD.has(task.status) && (
        <AddDependency
          candidates={candidates}
          onAdd={(id) => void change('task.addDependency', id)}
          busy={busy}
          placeholder={dependencies.length > 0 ? 'wait on another task…' : 'wait on a task…'}
        />
      )}
      {error && <span className="dep-error">{error}</span>}
    </>
  )
}

/**
 * How an outcome reads at a glance.
 *
 * ⛔ `blocked` is not a warning. The agent asked a person something and stopped; the run did its
 * work and is one answer away from continuing. It gets the same colour as `awaiting_human` — which is
 * what the task itself is now — rather than the amber that means something went wrong.
 */
/**
 * One compaction, as the operator needs to read it: what it cost, and what it bought.
 *
 * ⛔ **A request that never landed is shown, not hidden.** `landedAt === null` past the settle
 * window means the session was asked to compact and did not - which is the open question in HANDOFF
 * R6 about whether `/compact` is honoured on the `stream` transport at all. A pane that rendered
 * only successes would answer that question with an empty list, which reads exactly like "nothing
 * needed compacting".
 *
 * ⚠️ **"after" is genuinely unknown until a turn measures it**, and says so rather than showing a
 * zero. The boundary record carries the pre-size and no counterpart; the first turn afterwards is
 * what fills it in, so a session that never runs again keeps its dash forever. That dash is the
 * honest answer.
 */
/**
 * The button, and what it says when it cannot be pressed.
 *
 * ⛔ **Every disabled state names its reason**, never a bare "unavailable". There are two kinds and
 * an operator acts on them differently: *no eligible peer* passes on its own (an account comes back
 * into window), while *no recoverable diff* is permanent — the task landed before its commit range
 * was recorded and its branch is gone. Both arrive as one sentence from the daemon, which is the
 * only thing that can tell them apart.
 *
 * ⚠️ Offered only on a task that has finished. Grading work that is still moving would score a
 * snapshot and store it as if it were the result.
 */
/**
 * What this task put on the trunk, one row per commit.
 *
 * ⛔ **The only durable answer to "where did this work go".** The workspace is released and the
 * branch retired within seconds of a landing, so by the time anybody opens a finished task there is
 * no branch to look at — `branch` above names one that no longer exists. These are the commits
 * themselves, and they stay reachable from the target for as long as the history does.
 *
 * ⛔ **A list, never a range.** A task that landed twice — work, then a fix asked for on the same
 * thread — put two commits on the trunk with other tasks' work in between, and printing
 * `base..head` for that pair would claim the lot. Each row is one commit that was actually recorded.
 *
 * ⚠️ A row's SHA and subject are what was true when it was recorded, and a rewritten history would
 * leave them naming a commit that no longer resolves. That is not corrected here: this pane reports
 * the record, and `review.ts` is where reachability is checked before anything is graded on it.
 */
/**
 * ⛔ **How many rows read their own size when the pane opens.** Each total is one `git` call, and the
 * point of showing `+12 −3` on a row is that it is there before anybody asks — so the rows that fit
 * a normal task fetch on mount, and a thread that somehow carries more than this fetches on expand
 * instead. Neither is on a timer, and no row is ever read twice.
 */
const EAGER_COMMIT_TOTALS = 12

/**
 * One commit row: what it is, how big it was, and a press that opens its own diff in the Diff pane.
 *
 * ⛔ **The commit's own change, never the task's.** The pane reads `task.commitDiff` — `<sha>^!`,
 * this commit against its parent — so a task that landed twice shows two honest rows rather than
 * one range that would claim whatever landed in between. ⚠️ A row whose sha no longer resolves says
 * so: history can be rewritten under a record, and this pane reports the record.
 *
 * ⭐ **Opens the pane rather than unfolding here** (t425, 2026-09-13): this ledger is 300px wide,
 * and a patch drawn in it was the report that made the pane.
 */
function CommitRow({
  taskId,
  commit,
  eager
}: {
  taskId: string
  commit: TaskCommit
  eager: boolean
}): React.JSX.Element {
  const [summary, setSummary] = useState<TaskDiffSummary | null>(null)
  const [error, setError] = useState<string | null>(null)
  const pane = useDiffPane()
  const source = useMemo(
    () => ({ kind: 'commit' as const, sha: commit.sha, subject: commit.subject }),
    [commit.sha, commit.subject]
  )
  const shown = pane.request?.taskId === taskId && sameSource(pane.request.source, source)

  // ⚠️ The totals are read once, on mount, for the rows that fit a normal task; a thread that
  // somehow carries more fetches on the first press instead. Neither is on a timer.
  const wanted = eager || shown

  useEffect(() => {
    if (!wanted || summary !== null || error !== null) return
    let live = true
    void (async () => {
      try {
        const answer = await rpc('task.commitDiff', { id: taskId, sha: commit.sha })
        if (live) setSummary(answer)
      } catch (e) {
        if (live) setError(e instanceof Error ? e.message : 'could not read this commit')
      }
    })()
    return () => {
      live = false
    }
  }, [wanted, summary, error, taskId, commit.sha])

  return (
    <div className="side-run">
      <div className="side-run-head">
        {/* ⛔ The sha *is* the link, because it is the thing a person would otherwise copy into a
            terminal to see this. One press opens the same patch, in the same app. */}
        <button
          type="button"
          className="side-commit-link mono"
          onClick={() => (shown ? pane.close() : pane.open({ taskId, source }))}
          aria-pressed={shown}
          title={
            `${commit.sha}\n` +
            (commit.target ? `landed onto ${commit.target}\n` : '') +
            (commit.source === 'salvage'
              ? 'Recovered from this task’s own “Landed as …” message — it landed before ' +
                'commits were recorded.\n'
              : 'Recorded by the landing that made it.\n') +
            'Opens this commit’s own diff in the Diff pane.'
          }
        >
          <span className="diff-file-caret" aria-hidden>
            {shown ? '▾' : '›'}
          </span>
          {commit.sha.slice(0, 8)}
        </button>
        {/* ⚠️ The totals of the whole commit, not of the files listed: a truncated list still
            reports the real size. `n/a` where the commit could not be read — never a zero, which
            would say it changed nothing. */}
        {summary?.ok === true && counts(summary.insertions, summary.deletions)}
        {(error !== null || summary?.ok === false) && (
          <span className="diff-counts-none" title={error ?? summary?.reason ?? ''}>
            n/a
          </span>
        )}
        {commit.authoredAt !== null && <span className="num dim">{when(commit.authoredAt)}</span>}
      </div>
      {commit.subject && <div className="side-commit-subject">{commit.subject}</div>}
    </div>
  )
}

const CHILD_STATUS_PRIORITY = [
  'failed',
  'awaiting_human',
  'running',
  'dispatching',
  'landing',
  'grading',
  'queued to land',
  'queued',
  'blocked',
  'waiting for workers',
  'paused_user',
  'paused_quota',
  'turn ended',
  'idle',
  'completed',
  'cancelled'
]

/** Concise status breakdown for a collapsed `children` ledger row (e.g. `1 failed, 12 completed`). */
export function summarizeChildStatuses(
  children: ReadonlyArray<Pick<Task, 'status' | 'holdReason' | 'gradingWorkerId' | 'landing' | 'idleSince'>>
): string {
  const counts = new Map<string, number>()
  for (const child of children) {
    const label = statusLabel(child)
    counts.set(label, (counts.get(label) ?? 0) + 1)
  }
  const rank = (label: string): number => {
    const i = CHILD_STATUS_PRIORITY.indexOf(label)
    return i === -1 ? CHILD_STATUS_PRIORITY.length : i
  }
  return [...counts.entries()]
    .sort((a, b) => rank(a[0]) - rank(b[0]) || a[0].localeCompare(b[0]))
    .map(([label, n]) => `${n} ${label}`)
    .join(', ')
}

/** Collapsible ledger row for a plan's child tasks; folded by default so large splits stay compact. */
export function ChildrenFact({
  tasks,
  onOpenTask
}: {
  tasks: Task[]
  onOpenTask?: (taskId: string) => void
}): React.JSX.Element {
  const summary = summarizeChildStatuses(tasks)
  return (
    <Fact label="children" className="fact--children">
      <details className="fact-children-disclosure">
        <summary
          className="fact-children-summary"
          title={`${tasks.length} child ${tasks.length === 1 ? 'task' : 'tasks'}${summary ? `: ${summary}` : ''}`}
        >
          <span className="fact-children-caret" aria-hidden="true">
            ▶
          </span>
          <span>
            {tasks.length} {tasks.length === 1 ? 'task' : 'tasks'}
          </span>
          {summary && <span className="fact-children-status dim"> · {summary}</span>}
        </summary>
        <div className="fact-children-body">
          <DependencyList tasks={tasks} fallbackCount={0} onOpenTask={onOpenTask} />
        </div>
      </details>
    </Fact>
  )
}

/**
 * Collapsible list of commits landed by this task, folded by default so long histories do not
 * crowd the right status pane. Defers mounting rows (and their per-commit diff summary fetches)
 * until expanded.
 */
export function CommitsBox({ taskId, commits }: { taskId: string; commits: TaskCommit[] }): React.JSX.Element {
  const [opened, setOpened] = useState(false)
  return (
    <details
      className="detail-side-box side-commits-disclosure"
      onToggle={(e) => {
        if (e.currentTarget.open) setOpened(true)
      }}
    >
      <summary
        className="side-label side-commits-summary"
        title={
          'Every commit this task landed on its target, oldest first. The branch is deleted when a ' +
          'task lands, so these SHAs are what identifies the work afterwards. Press one to read its ' +
          'own diff.'
        }
      >
        <span className="side-commits-caret" aria-hidden="true">
          ▶
        </span>
        <span className="side-commits-title">commits in this task</span>
        <span className="side-commits-count">({commits.length})</span>
      </summary>
      {opened && (
        <div className="side-commits-body">
          {commits.map((commit) => (
            <CommitRow
              key={commit.sha}
              taskId={taskId}
              commit={commit}
              eager={commits.length <= EAGER_COMMIT_TOTALS}
            />
          ))}
        </div>
      )}
    </details>
  )
}

/**
 * How long this reviewer takes, as far as anybody here knows.
 *
 * ⛔ Says "not yet known" rather than an average of other accounts. A local endpoint's pace is a
 * property of the operator's own machine — a 27B model on a consumer GPU answers minutes after a
 * hosted one would have — and borrowing another agent's number would set an expectation this app
 * has no evidence for.
 */
function QualityReviewBox({
  task,
  reviews,
  refresh
}: {
  task: Task
  reviews: QualityReview[]
  refresh: () => Promise<void>
}): React.JSX.Element | null {
  const [eligibility, setEligibility] = useState<
    {
      ok: boolean
      reviewers: Array<{
        workerId: string
        label: string
        model: string | null
        effort: string | null
        /** The median review this account has actually completed here, or null for never. */
        typicalMs: number | null
      }>
      reason: string
    } | null
  >(null)
  const [reviewerId, setReviewerId] = useState('auto')
  const [running, setRunning] = useState(false)
  const [stopping, setStopping] = useState(false)
  const [failed, setFailed] = useState<string | null>(null)
  const finished = task.status === 'completed' || task.status === 'cancelled'
  const latest = reviews.find((r) => r.status === 'complete') ?? null
  const completed = reviews.filter((r) => r.status === 'complete' && r.composite !== null)
  const pending = reviews.find((r) => r.status === 'pending') ?? null

  useEffect(() => {
    if (!finished) return
    setReviewerId('auto')
    void rpc('review.eligibility', { taskId: task.id })
      .then(setEligibility)
      .catch(() => setEligibility(null))
  }, [task.id, finished, reviews.length])

  // ⛔ A grade in flight always has a way to stop it, whatever the task went on to do. The box used
  // to be drawn only on a finished task, so a review still pending when its task was reopened
  // showed *grading…* in the ledger with no control anywhere that could end it (t217/t220).
  if (!finished && !pending) return null

  const request = async () => {
    setRunning(true)
    setFailed(null)
    try {
      const result = await rpc('review.request', {
        taskId: task.id,
        workerId: reviewerId === 'auto' ? null : reviewerId
      })
      if (!result.ok) setFailed(result.reason)
      await refresh()
    } catch (err) {
      setFailed(errorMessage(err))
    } finally {
      setRunning(false)
    }
  }

  const stop = async () => {
    setStopping(true)
    setFailed(null)
    try {
      const result = await rpc('review.cancel', { reviewId: pending?.id, taskId: task.id })
      if (!result.ok) setFailed(result.reason)
      await refresh()
    } catch (err) {
      setFailed(errorMessage(err))
    } finally {
      setStopping(false)
    }
  }

  return (
    <div className="detail-side-box">
      <div
        className="side-label"
        title={
          'A second agent grades this task’s diff against a published rubric. It is never the agent ' +
          'that did the work, and nothing in the fleet gates on the score — it is an instrument.'
        }
      >
        quality review
      </div>
      {latest && (
        // ⚠️ `qualityScore` folds in the operator's own rating when there is one, so the denominator
        // shown here is the task's, not the peer list's — or the number would not match its count.
        <div className="side-run-fact">
          <span className="side-run-key">{task.qualityReviewCount > 1 ? 'average:' : 'score:'}</span>
          <span className="side-run-val">
            <strong className="num">{task.qualityScore?.toFixed(1) ?? '—'} / 10</strong>
            <span className="dim">
              {' '}· {completed.length} peer {completed.length === 1 ? 'review' : 'reviews'}
              {task.qualityManualCount > 0 ? ' and your rating' : ''}
            </span>
          </span>
        </div>
      )}
      <select
        className="reassign-select quality-review-select"
        aria-label="Quality review worker"
        value={reviewerId}
        disabled={running || stopping || Boolean(pending) || !eligibility?.ok}
        onChange={(event) => setReviewerId(event.target.value)}
      >
        <option value="auto">Auto · random available small model</option>
        {eligibility?.reviewers.map((reviewer) => (
          <option key={reviewer.workerId} value={reviewer.workerId}>
            {reviewer.label}
            {reviewer.model ? ` · ${modelLabel(reviewer.model)}` : ' · CLI default'}
            {reviewer.effort ? ` · ${reviewer.effort}` : ''}
            {reviewer.typicalMs === null ? '' : ` · ~${duration(reviewer.typicalMs)}`}
          </option>
        ))}
      </select>
      <button
        type="button"
        className="btn"
        disabled={running || stopping || Boolean(pending) || !eligibility?.ok}
        onClick={() => void request()}
      >
        {running ? 'grading…' : latest ? 'Review again' : 'Request review'}
      </button>
      {(pending || task.gradingWorkerId || running) && (
        // ⚠️ `btn--warn`, not another plain `btn`: stacked under an identical-looking Request button
        // it read as part of the same control, which is how t220 could see a grade it could not stop.
        <button
          type="button"
          className="btn btn--warn"
          disabled={stopping}
          onClick={() => void stop()}
          title="Stops this read-only grade. The task and any completed reviews are unchanged."
        >
          {stopping ? 'stopping…' : 'Stop grading'}
        </button>
      )}
      <div className="side-note dim">
        {pending
          ? `Grading since ${when(pending.createdAt)}. Stop grading ends it; the task and every completed review are unchanged.`
          : eligibility === null
          ? 'checking whether a peer can review this…'
          : eligibility.ok
            ? reviewerId === 'auto'
              ? 'Auto chooses randomly from the currently available routable peers; each uses its small review model'
              : `The selected peer will be checked for current availability, then grade this using its small review model. ${paceNote(eligibility.reviewers.find((r) => r.workerId === reviewerId)?.typicalMs ?? null)}`
            : eligibility.reason}
      </div>
      {failed && <div className="side-note warn">{failed}</div>}
    </div>
  )
}

/**
 * A human's overall verdict sits beside, never inside, the peer-review rubric.
 *
 * ⛔ One rating per task, and it is editable: the daemon caps `manual_reviews` at one row per task
 * (`createManualReview`), so this box is either the form for a first rating or the stored one with
 * Edit and Delete. Editing reuses the same select and textarea, pre-filled, and Save goes to
 * `review.manual.update` rather than creating a second row.
 */
function ManualReviewBox({
  task,
  reviews,
  refresh
}: {
  task: Task
  reviews: ManualReview[]
  refresh: () => Promise<void>
}): React.JSX.Element | null {
  const existing = reviews[0] ?? null
  const [score, setScore] = useState('')
  const [explanation, setExplanation] = useState('')
  const [editing, setEditing] = useState(false)
  const [busy, setBusy] = useState(false)
  const [failure, setFailure] = useState<string | null>(null)
  const finished = task.status === 'completed' || task.status === 'cancelled'
  if (!finished) return null

  const beginEdit = () => {
    if (!existing) return
    setScore(String(existing.score))
    setExplanation(existing.explanation)
    setFailure(null)
    setEditing(true)
  }

  const cancelEdit = () => {
    setEditing(false)
    setScore('')
    setExplanation('')
    setFailure(null)
  }

  const submit = async () => {
    setBusy(true)
    setFailure(null)
    try {
      const result = existing
        ? await rpc('review.manual.update', { reviewId: existing.id, score: Number(score), explanation })
        : await rpc('review.manual.create', { taskId: task.id, score: Number(score), explanation })
      if (result.ok) {
        setScore('')
        setExplanation('')
        setEditing(false)
      } else {
        setFailure(result.reason)
      }
      await refresh()
    } catch (err) {
      setFailure(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const remove = async () => {
    if (!existing) return
    setBusy(true)
    setFailure(null)
    try {
      const result = await rpc('review.manual.delete', { reviewId: existing.id })
      if (!result.ok) setFailure(result.reason)
      else setEditing(false)
      await refresh()
    } catch (err) {
      setFailure(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const form = (
    <>
      <select
        className="reassign-select quality-review-select"
        aria-label="Your quality rating"
        value={score}
        disabled={busy}
        onChange={(event) => setScore(event.target.value)}
      >
        <option value="">Rate the agent’s work…</option>
        {Array.from({ length: 11 }, (_, value) => (
          <option key={value} value={String(value)}>{value} / 10</option>
        ))}
      </select>
      <textarea
        className="compose-input"
        rows={2}
        value={explanation}
        disabled={busy}
        placeholder="Briefly explain this rating…"
        onChange={(event) => setExplanation(event.target.value)}
      />
      <div className="manual-review-actions">
        {existing && (
          <button type="button" className="btn" disabled={busy} onClick={cancelEdit}>
            Cancel
          </button>
        )}
        <button
          type="button"
          className="btn"
          disabled={busy || score === '' || !explanation.trim()}
          onClick={() => void submit()}
        >
          {busy ? 'saving…' : existing ? 'Save changes' : 'Save your review'}
        </button>
      </div>
    </>
  )

  return (
    <div className="detail-side-box">
      <div
        className="side-label"
        title="Your overall 0–10 rating and explanation. It counts in this task’s quality score and in quality reporting, but does not use the peer-review rubric."
      >
        your review
      </div>
      {existing && !editing && (
        <div className="side-run">
          <div className="side-run-head">
            <strong className="num">{existing.score} / 10</strong>
            <span className="dim">{when(existing.createdAt)}</span>
          </div>
          <div className="side-note">{existing.explanation}</div>
          <div className="manual-review-actions">
            <button type="button" className="btn" disabled={busy} onClick={beginEdit}>
              Edit
            </button>
            <button
              type="button"
              className="btn btn--danger btn--ghost"
              disabled={busy}
              title="Remove your rating. The task’s quality score is recomputed from any peer reviews that remain."
              onClick={() => void remove()}
            >
              {busy ? 'deleting…' : 'Delete'}
            </button>
          </div>
        </div>
      )}
      {(!existing || editing) && form}
      <div className="side-note dim">
        {existing
          ? 'One rating per task: edit it if you change your mind.'
          : 'This is an overall rating, not a seven-dimension rubric score.'}
      </div>
      {failure && <div className="side-note warn">{failure}</div>}
    </div>
  )
}

const COMPOSE_ATTACH_OPTIONS: PillOption[] = [
  { value: 'file', label: 'Add file or image' },
  { value: 'folder', label: 'Add folder' }
]

/**
 * Say something to a task.
 *
 * ⛔ The cheap half of a mid-flight question. A note into a live session is a cache read — `0.1·C`,
 * and it refreshes the TTL. The same note delivered by restarting the task is `2.0·C` plus everything
 * the successor has to rediscover about the branch. Nothing is lost when there is no live session:
 * the note waits and is prepended to the next run's prompt instead.
 *
 * ⚠️ Its own layout, not `.form-row`. That is a three-column grid built for a labelled settings form,
 * and this row has no label — so the input landed in the 110px label track and the Send button was
 * drawn on top of what somebody was typing.
 */
function Compose({
  task,
  refresh,
  onStop,
  onComplete,
  blocking,
  work,
  choice,
  delegateCanToolSplit,
  liveAdapterCaps
}: {
  task: Task
  refresh: () => Promise<void>
  onStop: () => Promise<void>
  onComplete: () => Promise<void>
  blocking: number
  work: PendingWorkState
  choice: ReassignChoice
  /** Whether the worker can file splits by tool (via native MCP or CLI helper) (t706, t1289). */
  delegateCanToolSplit: boolean | null
  /** Capabilities of the currently live session's adapter, when running. */
  liveAdapterCaps?: AdapterInfo['capabilities'] | null
}): React.JSX.Element {
  // ⭐ Seeded from the draft this task's box was left holding (t979): the box unmounts with its
  //    thread, and what was typed there is the person's until they send it or empty it themselves.
  const [restored] = useState(() => readReplyDraft(task.id))
  const [text, setText] = useState(restored.text)
  // ⭐ A slash command the person picked (t704), held as a chip at the head of the box and sent as
  //    its own field — never left in the text for anything to parse back out later.
  const [command, setCommand] = useState<ThreadCommand | null>(() => draftCommand(restored))
  const commandMenu = command ? [] : commandMatches(text)
  const [sendingMode, setSendingMode] = useState<'send' | 'queue' | null>(null)
  const sending = sendingMode !== null
  const [stopping, setStopping] = useState(false)
  const [completing, setCompleting] = useState(false)
  const [outcome, setOutcome] = useState<string | null>(null)
  // ⛔ What the daemon refused. A rejected send used to vanish into `void send()` — t777's Reassign
  // to Antigravity was refused at the door, and the only trace was a WARN line in the daemon log.
  const [sendError, setSendError] = useState<string | null>(null)
  const [delegateError, setDelegateError] = useState<string | null>(null)
  useEffect(() => {
    setDelegateError(null)
  }, [task.id])
  // ⛔ The status the task was at when `outcome` was recorded, so the hint can tell *its own*
  // send apart from a later one. Without this, "Queued — same thread…" stayed on screen forever:
  // the requeue is resolved by a scheduler tick minutes later, off in daemon state this component
  // never watches, so nothing ever cleared the message that answered a question already settled.
  const outcomeStatus = useRef<Task['status'] | null>(null)
  const { settings } = useUiSettings()
  const paste = usePastedImages(useMemo(() => draftImages(restored), [restored]))
  const attachmentPickerRef = useRef<HTMLInputElement>(null)
  const remoteFleet = useIsRemote()
  // ⛔ On every change rather than on unmount, for the reason `NewTask` gives: a cleanup does not run
  //    when the window is closed, and "I typed a paragraph and it went" is the same complaint.
  const commandId = command?.id ?? null
  useEffect(() => {
    writeReplyDraft(task.id, { text, commandId, attachments: scratchAttachments(paste.images) })
  }, [task.id, text, commandId, paste.images])
  const running = task.status === 'running' || task.status === 'assigned'
  const stoppable = STOPPABLE.has(task.status)
  // ⭐ Stopped by you or idle after a turn: show Complete beside Send (t669, t1796). Stop and
  // Complete are the two ways to rest a task, and offering both on every turn was half of what made
  // the old *your call* card read as a form in the middle of a chat.
  const stoppedByYou = task.status === 'paused_user'
  const completable = COMPLETABLE.has(task.status)
  const isFailed = task.status === 'failed'
  // ⚠️ Only between runs: the pin decides the *next* dispatch, not the run in front of you.
  const reassigning = choice.changed && !running && !choice.invalidModelMessage
  // ⚠️ A command chip alone is a message: `/delegate` with nothing after it means *what we have just
  //    been discussing*, and the daemon's wrapper says so.
  const hasBody = text.trim().length > 0 || paste.ids.length > 0 || command !== null
  // ⚠️ With nothing typed on a stopped or failed task the button resumes / retries it — the banner that used to hold
  // Resume is gone, and a primary button that could not be pressed there would be a dead end.
  const resuming = (stoppedByYou || isFailed) && !hasBody && !reassigning

  const canSend = (hasBody || reassigning || resuming) && !sending && !paste.busy

  const send = async (delivery: 'send' | 'queue' = 'send') => {
    const body = text.trim()
    if (!body && paste.ids.length === 0 && !command && !reassigning && !resuming) return
    if (sending || paste.busy) return
    setSendingMode(delivery)
    setSendError(null)
    try {
      if (resuming) {
        await rpc('task.resume', { id: task.id })
        await refresh()
        return
      }
      // ⛔ The pin first, in one write, then the message that starts the run on it. `task.message`
      // is the one RPC that continues a resting task, and it takes a text: with nothing typed the
      // reassignment says the smallest thing a person could plausibly have meant — *Continue.*
      if (reassigning) await choice.apply()
      const result = await rpc('task.message', {
        id: task.id,
        text: body || (reassigning && !command ? 'Continue.' : ''),
        ...(paste.ids.length > 0 ? { attachmentIds: paste.ids } : {}),
        ...(command ? { command: command.id } : {}),
        ...(delivery === 'queue' ? { delivery: 'queue' } : {})
      })
      setText('')
      setCommand(null)
      paste.clear()
      // ⚠️ Also by hand: the person may have opened another task while this send was in flight, and
      //    an unmounted box writes nothing, so the draft of a message already sent would come back.
      clearReplyDraft(task.id)
      setOutcome(result.outcome)
      outcomeStatus.current = task.status
      await refresh()
    } catch (err) {
      setSendError(errorMessage(err))
    } finally {
      setSendingMode(null)
    }
  }

  // ⛔ Clears the hint once the task's status has moved on from the send that produced it — a
  // requeue resolves into `running`/`assigned` on a later scheduler tick, and a delivery resolves
  // when that running turn ends. Either way, the status itself has already said what happened;
  // the hint saying it too is now stale, not informative.
  useEffect(() => {
    if (outcome && outcomeHintStale(task.status, outcomeStatus.current)) {
      setOutcome(null)
      outcomeStatus.current = null
    }
  }, [task.status, outcome])

  const stop = async () => {
    setStopping(true)
    try {
      await onStop()
    } finally {
      setStopping(false)
    }
  }

  const complete = async () => {
    // ⛔ **The warning is a first press, not a dialog**, and it is armed only when something would
    // actually be lost: Complete releases the workspace back to the pool, so over uncommitted files
    // it is the one irreversible button here. A confirmation on every press would be trained away.
    if (work.controls.uncommitted && !work.confirmFinish) {
      work.setConfirmFinish(true)
      return
    }
    setCompleting(true)
    try {
      await onComplete()
    } finally {
      setCompleting(false)
    }
  }

  return (
    <div className="compose">
      {/* ⚠️ Outside the row, anchored to `.compose`: a row child is measured as a control beside the
          box, and the box has to stay the widest thing there (L3). */}
      {commandMenu.length > 0 && (
        <div className="compose-command-menu" role="listbox" aria-label="Commands">
          {commandMenu.map((c, idx) => (
            <button
              key={c.id}
              type="button"
              role="option"
              aria-selected={idx === 0}
              className={`compose-command-option${idx === 0 ? ' compose-command-option--active' : ''}`}
              onClick={() => {
                setCommand(c)
                setText('')
              }}
            >
              <span className="compose-command-icon" aria-hidden="true">
                <SlashCommandIcon size={14} />
              </span>
              <span className="compose-command-text">
                <span className="compose-command-slash">{c.slash}</span>
                <span className="compose-command-desc dim">{c.detail}</span>
              </span>
              {idx === 0 && (
                <span className="compose-command-enter" aria-hidden="true">
                  <ReturnKeyIcon size={11} />
                </span>
              )}
            </button>
          ))}
        </div>
      )}
      <div className="compose-row">
        <input
          ref={attachmentPickerRef}
          type="file"
          multiple
          hidden
          onChange={(e) => {
            const files = [...(e.currentTarget.files ?? [])]
            e.currentTarget.value = ''
            void paste.addFiles(files)
          }}
        />
        <Pill
          className="composer-attachment"
          ariaLabel="Add attachment"
          title="Attach file, image, or folder"
          label="+"
          menu={(close) => (
            <PillOptions
              // ⚠️ A folder is attached by *path*, and the OS picker only knows this computer's
              // disk; on a remote fleet that path would name nothing. Files upload their bytes.
              options={remoteFleet ? COMPOSE_ATTACH_OPTIONS.filter((o) => o.value !== 'folder') : COMPOSE_ATTACH_OPTIONS}
              value=""
              ariaLabel="Add attachment"
              onPick={(next) => {
                close()
                if (next === 'file') attachmentPickerRef.current?.click()
                else if (next === 'folder') void paste.addFolders()
              }}
            />
          )}
        />
        {command && (
          <span className="compose-command-chip" title={command.detail}>
            {command.label}
            <button
              type="button"
              className="compose-command-chip-x"
              aria-label={`Remove ${command.label}`}
              onClick={() => setCommand(null)}
            >
              ×
            </button>
          </span>
        )}
        <textarea
          className="compose-input"
          rows={1}
          value={text}
          placeholder={
            command
              ? 'What should be delegated? Empty means what you have just been discussing'
              : running
                ? 'Reply to the agent working on this — it goes into the running session'
                : 'Ask for the next thing — this continues the task, it does not file a new one. Type / for commands'
          }
          onChange={(e) => {
            // ⛔ Recognised the moment the command word is finished, and turned into a chip then —
            //    so what is sent is the chip and the words after it, never the slash text.
            const hit = command ? null : leadingCommand(e.target.value)
            if (hit) {
              setCommand(hit.command)
              setText(hit.rest)
            } else {
              setText(e.target.value)
            }
          }}
          onPaste={paste.onPaste}
          onDrop={paste.onDrop}
          onDragOver={paste.onDragOver}
          onKeyDown={(e) => {
            // A partly typed `/…`: Enter or Tab picks the first command rather than sending it.
            if ((e.key === 'Enter' || e.key === 'Tab') && !e.shiftKey && commandMenu.length > 0) {
              e.preventDefault()
              setCommand(commandMenu[0]!)
              setText('')
              return
            }
            // Backspace at the very start of the box takes the chip off, and keeps the words.
            if (
              e.key === 'Backspace' &&
              command &&
              e.currentTarget.selectionStart === 0 &&
              e.currentTarget.selectionEnd === 0
            ) {
              e.preventDefault()
              setCommand(null)
              return
            }
            if (isSubmitKey(e, settings.enterBehavior) && canSend && (hasBody || reassigning)) {
              e.preventDefault()
              void send()
            }
          }}
        />
        {/* ⛔ Beside the box you would otherwise type into, because the two are the same decision.
            An operator watching a run go the wrong way has exactly two moves — say something to it,
            or stop it — and until now only one of them was here: stopping meant leaving the thread,
            finding the row again in the table and opening its action menu, which is three
            navigations away from the words that made you want to stop.
            ⚠️ Not disabled while sending, and not the primary. Stopping a run that is mid-reply is
            a legitimate thing to want, and this is the destructive-looking half of a pair where the
            other half is the ordinary action.
            ⚠️ One group, so that when the row is too narrow for the box and its controls side by
            side (`.compose-row` wraps), Stop and Send drop under the box *together* rather than
            Send alone leaving Stop stranded beside the box. */}
        <span className="compose-actions">
          {completable && (
            <button
              className="btn btn--ok"
              disabled={completing}
              title={completeTitle(task, blocking, work)}
              onClick={() => void complete()}
            >
              {completing ? 'Completing…' : work.confirmFinish && work.controls.uncommitted ? 'Complete anyway' : 'Complete'}
            </button>
          )}
          {stoppable && (
            <button
              className="btn btn--danger"
              disabled={stopping}
              title="Stop the work and park this task. Destroys nothing — the branch and the workspace are kept, and Resume picks it back up."
              onClick={() => void stop()}
            >
              {stopping ? 'Stopping…' : 'Stop'}
            </button>
          )}
          {reassigning || resuming ? (
            <button
              className="btn btn--primary compose-send-btn"
              disabled={!canSend}
              title={
                reassigning
                  ? 'Moves this task to the worker, model and effort chosen below and starts its next run on this same thread, with your message if you typed one.'
                  : isFailed
                    ? 'Puts this failed task back in the queue to run again. Type a message first to send it with the retry.'
                    : 'Puts this task back in the queue. Type a message first to send it with the resume.'
              }
              onClick={() => void send('send')}
            >
              <span>
                {sending
                  ? reassigning
                    ? 'Reassigning…'
                    : isFailed
                      ? 'Retrying…'
                      : 'Sending…'
                  : reassigning
                    ? 'Reassign'
                    : isFailed
                      ? 'Retry'
                      : 'Resume'}
              </span>
            </button>
          ) : (
            <SplitButton
              className="compose-send-split"
              tone="primary"
              align="right"
              caret={<ChevronDownIcon size={12} />}
              disabled={!canSend}
              ariaLabel="Send"
              menuAriaLabel="Send options"
              value="send"
              label={
                <span className="compose-send-label">
                  <span>
                    {sendingMode === 'queue'
                      ? 'Queuing…'
                      : sendingMode === 'send'
                        ? 'Sending…'
                        : 'Send'}
                  </span>
                  {!sending && <SendArrowIcon size={13} />}
                </span>
              }
              options={[
                {
                  value: 'send',
                  label: 'Send',
                  hint: running
                    ? liveAdapterCaps?.streamPrompts === 'once'
                      ? 'Queues for the next turn (this CLI cannot accept mid-turn input)'
                      : liveAdapterCaps?.promptDuringTurn === 'queued'
                        ? 'Deliver now (pauses and resumes this conversation — CLI cannot steer mid-turn)'
                        : 'Deliver into the running turn without cancelling'
                    : 'Send reply now'
                },
                {
                  value: 'queue',
                  label: 'Queue',
                  hint: running
                    ? 'Wait until the active turn finishes before delivering'
                    : 'Queue for the next run'
                }
              ]}
              onAct={(next) => void send(next === 'queue' ? 'queue' : 'send')}
            />
          )}
        </span>
      </div>
      <ImageChips paste={paste} />
      <AssignPills
        choice={choice}
        disabled={running || sending}
        disabledReason="Reassign once this turn ends, or Stop it first — the choice decides the next run, not this one."
        extra={<DelegatePill task={task} refresh={refresh} onFailure={setDelegateError} />}
        notices={<DelegateNotice task={task} canToolSplit={delegateCanToolSplit} failure={delegateError} />}
      />
      {/*
        ⛔ This used to say "Nothing is running, so this waits… prepended to the prompt the next run
        starts with" — which was true of the code and false of the world, because a finished task has
        no next run. The message went into a still-warm session and produced nothing anybody could
        see. It now starts one, and the hint says which of the two happened.
      */}
      {/* ⚠️ Only after a send, and one short line: the placeholder already says what the box does. */}
      {outcome === 'requeued' && <p className="compose-hint">Queued — same thread, same session where it can.</p>}
      {outcome === 'delivered' && <p className="compose-hint">Delivered into the running turn.</p>}
      {outcome === 'queued' && (
        <p className="compose-hint">
          {running ? 'Queued — waits until the current turn finishes.' : 'Queued — waits for the next run.'}
        </p>
      )}
      {sendError && <p className="compose-assign-error" role="alert">{sendError}</p>}
    </div>
  )
}

/**
 * Take this task out of the fleet's own statistics, or put it back.
 *
 * ⛔ **For a measurement that is wrong, not for a result somebody dislikes**, and the tooltip says
 * so because nothing else can stop it being used the other way. The case it was built for: t52
 * reported 639 minutes of agent time against a 9.8-minute median for the same model, because a run
 * reaped with *"orchestratord restarted"* carried ten and a half hours of daemon downtime inside its
 * span. That reading is now clamped at source; this is for the next one nobody has thought of yet.
 *
 * ⚠️ **Not a delete and not a hide.** The task keeps its thread, its runs, its price and its place
 * in every list. What stops is its contribution to Statistics, to the pace factor the router reads,
 * and to every quality aggregate.
 */
function StatsExclusionToggle({
  task,
  onChanged
}: {
  task: Task
  onChanged?: () => Promise<void>
}): React.JSX.Element {
  const excluded = Boolean(task.excludedFromStats)
  const included = !excluded
  const { busy, note, run: toggle } = useAction(
    () => rpc('task.setStatsExcluded', { id: task.id, excluded: !excluded }),
    { onSuccess: onChanged }
  )

  const title = excluded
    ? 'This task is excluded from Statistics, out of the pace factor the router reads, ' +
      'and out of every quality aggregate. Toggle on to count it in statistics again.'
    : 'This task is included in Statistics, in the pace factor the router reads, and in quality aggregates. ' +
      'Toggle off to leave it out (for a measurement that is wrong — an active time no agent could have spent, ' +
      'a price attributed to the wrong window).'

  return (
    <div className="stats-toggle">
      <SettingSwitch
        label="Include in statistics"
        on={included}
        busy={busy}
        title={title}
        onToggle={() => void toggle()}
      />
      {note && <div className="note">{note}</div>}
    </div>
  )
}

function EpochConfigDisclosure({
  task,
  resolved,
  onChanged
}: {
  task: Task
  resolved?: ResolvedEpochPolicy
  onChanged: () => Promise<void>
}): React.JSX.Element {
  const existing = task.epochPolicy ?? {}
  const [thresholdK, setThresholdK] = useState(
    String(Math.round((existing.thresholdTokens ?? resolved?.thresholdTokens ?? 500_000) / 1000))
  )
  const [thresholdPct, setThresholdPct] = useState(
    String(Math.round((existing.thresholdPct ?? resolved?.thresholdPct ?? 0.65) * 100))
  )
  const [briefMode, setBriefMode] = useState<EpochBriefMode>(
    existing.briefMode ?? resolved?.briefMode ?? 'hybrid'
  )
  const [onCompact, setOnCompact] = useState<boolean>(
    existing.rolloutOnVendorCompact ?? resolved?.rolloutOnVendorCompact ?? true
  )
  const [instructions, setInstructions] = useState(existing.instructions ?? '')
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string | null>(null)

  const save = async (): Promise<void> => {
    setBusy(true)
    setNote(null)
    try {
      const k = Number(thresholdK)
      const pct = Number(thresholdPct)
      const policy: TaskEpochPolicy = {
        ...existing,
        thresholdTokens: Number.isFinite(k) && k >= 50 ? Math.min(2000, Math.round(k)) * 1000 : null,
        thresholdPct:
          Number.isFinite(pct) && pct >= 25 ? Math.min(95, Math.round(pct)) / 100 : null,
        briefMode,
        rolloutOnVendorCompact: onCompact,
        instructions: instructions.trim() ? instructions.trim() : null
      }
      await rpc('task.setEpochPolicy', { id: task.id, policy })
      setNote('Saved')
      await onChanged()
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const reset = async (): Promise<void> => {
    setBusy(true)
    setNote(null)
    try {
      await rpc('task.setEpochPolicy', { id: task.id, policy: null })
      setNote('Reset to inherited')
      await onChanged()
    } catch (err) {
      setNote(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <details className="epoch-config-disclosure">
      <summary>Configure…</summary>
      <div className="epoch-config-body">
        <div className="epoch-settings-inline">
          <label className="epoch-settings-field">
            <span>Threshold (k)</span>
            <input
              type="number"
              className="text-input epoch-num-input"
              min={50}
              max={2000}
              step={50}
              disabled={busy}
              value={thresholdK}
              onChange={(e) => setThresholdK(e.target.value)}
            />
          </label>
          <label className="epoch-settings-field">
            <span>Max %</span>
            <input
              type="number"
              className="text-input epoch-num-input"
              min={25}
              max={95}
              step={5}
              disabled={busy}
              value={thresholdPct}
              onChange={(e) => setThresholdPct(e.target.value)}
            />
          </label>
        </div>
        <label className="epoch-settings-field">
          <span>Brief mode</span>
          <select
            className="finish-picker"
            value={briefMode}
            disabled={busy}
            onChange={(e) => setBriefMode(e.target.value as EpochBriefMode)}
          >
            <option value="hybrid">{EPOCH_BRIEF_MODE_LABELS.hybrid}</option>
            <option value="daemon">{EPOCH_BRIEF_MODE_LABELS.daemon}</option>
          </select>
        </label>
        <label className="epoch-settings-check">
          <input
            type="checkbox"
            checked={onCompact}
            disabled={busy}
            onChange={(e) => setOnCompact(e.target.checked)}
          />
          <span>Roll out after vendor auto-compact</span>
        </label>
        <label className="epoch-settings-field">
          <span>Rollout instructions</span>
          <textarea
            className="text-input"
            rows={2}
            disabled={busy}
            value={instructions}
            placeholder="Optional task-specific fresh-start instructions…"
            onChange={(e) => setInstructions(e.target.value)}
          />
        </label>
        <div className="tbl-actions">
          <button type="button" className="btn btn--primary btn--xs" disabled={busy} onClick={() => void save()}>
            Save
          </button>
          <button type="button" className="btn btn--ghost btn--xs" disabled={busy} onClick={() => void reset()}>
            Reset
          </button>
          {note && <span className="dim">{note}</span>}
        </div>
      </div>
    </details>
  )
}

function EpochRolloutModal({
  task,
  currentEpochNum,
  resolvedPolicy,
  latestSession,
  now,
  onClose,
  onRolledOut
}: {
  task: Task
  currentEpochNum: number
  resolvedPolicy?: ResolvedEpochPolicy
  latestSession: Session | null
  now: number
  onClose: () => void
  onRolledOut: () => Promise<void>
}): React.JSX.Element {
  const [mode, setMode] = useState<'hybrid' | 'daemon' | 'custom'>(
    resolvedPolicy?.briefMode ?? 'hybrid'
  )
  const [brief, setBrief] = useState('')
  const [instructions, setInstructions] = useState(resolvedPolicy?.instructions ?? '')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const cacheWarm = Boolean(
    latestSession?.cacheExpiresAt && latestSession.cacheExpiresAt > now + 15_000
  )

  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (e.key === 'Escape' && !busy) onClose()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [busy, onClose])

  const submit = async (): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      await rpc('task.rolloutEpoch', {
        id: task.id,
        brief: mode === 'custom' ? brief.trim() : null,
        instructions: instructions.trim() ? instructions.trim() : null,
        briefMode: mode === 'daemon' ? 'daemon' : 'hybrid'
      })
      await onRolledOut()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div
      className="confirm-shade"
      role="presentation"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose()
      }}
    >
      <section
        className="task-composer-modal epoch-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby="epoch-rollout-title"
      >
        <header className="wizard-head">
          <div>
            <h3 id="epoch-rollout-title">Start Epoch {currentEpochNum + 1}</h3>
            <p className="wizard-sub">
              Closes Epoch {currentEpochNum} and starts a fresh conversation inside t{task.seq}.
              Branch, children, delegations, and thread history stay intact.
            </p>
          </div>
          <button type="button" className="btn btn--ghost" aria-label="Close" disabled={busy} onClick={onClose}>
            ✕
          </button>
        </header>

        <div className="epoch-modal-body">
          <div className="dim">
            {latestSession?.contextTokens
              ? `Current context: ${tokens(latestSession.contextTokens)}`
              : 'Current context: unknown'}
            {resolvedPolicy
              ? ` · Threshold: ${tokens(resolvedPolicy.effectiveThresholdTokens)}`
              : ''}
            {` · Cache: ${cacheWarm ? 'warm' : 'cold / expired'}`}
          </div>

          <div className="epoch-mode-options" role="radiogroup" aria-label="Epoch brief mode">
            {(
              [
                ['hybrid', 'Hybrid (graceful wrap-up if warm, else daemon)'],
                ['daemon', 'Daemon snapshot (0 tokens)'],
                ['custom', 'Custom brief']
              ] as const
            ).map(([val, label]) => (
              <label key={val} className="wizard-check">
                <input
                  type="radio"
                  name="epoch-brief-mode"
                  value={val}
                  checked={mode === val}
                  disabled={busy}
                  onChange={() => setMode(val)}
                />
                <span className="wizard-check-label">{label}</span>
              </label>
            ))}
          </div>

          {mode === 'custom' ? (
            <label className="epoch-settings-field">
              <span>Epoch {currentEpochNum + 1} brief</span>
              <textarea
                className="text-input"
                rows={5}
                disabled={busy}
                value={brief}
                placeholder="Summarize objective, settled decisions, files to read, and next steps…"
                onChange={(e) => setBrief(e.target.value)}
              />
            </label>
          ) : (
            <label className="epoch-settings-field">
              <span>Extra rollout instructions (optional)</span>
              <textarea
                className="text-input"
                rows={3}
                disabled={busy}
                value={instructions}
                placeholder="Optional guidance included in the Epoch Brief…"
                onChange={(e) => setInstructions(e.target.value)}
              />
            </label>
          )}

          {error && <div className="alert">{error}</div>}
        </div>

        <footer className="tbl-actions epoch-modal-foot">
          <button type="button" className="btn btn--ghost" disabled={busy} onClick={onClose}>
            Cancel
          </button>
          <button
            type="button"
            className="btn btn--primary"
            disabled={busy || (mode === 'custom' && !brief.trim())}
            onClick={() => void submit()}
          >
            {busy ? 'Starting…' : `Start Epoch ${currentEpochNum + 1}`}
          </button>
        </footer>
      </section>
    </div>
  )
}
