import { sessionEnded } from '@shared/protocol'
import { Component, useCallback, useEffect, useMemo, useRef, useState, type ErrorInfo, type ReactNode } from 'react'
import type { Project, PullRequestDelivery, ResourceAvailability, Task } from '@shared/tasks'
import {
  fleetCounts,
  rpc,
  useAppInfo,
  useDaemonEvents,
  useDaemonStatus,
  useFleet,
  useNow,
  useQualityBatchRunning,
  useUpdateStatus
} from './lib/daemon'
import {
  clampZoom,
  readZoomFactor,
  writeZoomFactor,
  applyZoomFactor,
  MIN_ZOOM,
  MAX_ZOOM,
  DEFAULT_ZOOM,
  ZOOM_STEP
} from './lib/zoom'
import { FleetStrip } from './components/FleetStrip'
import { Workers } from './components/Workers'
import { AutoModelSettings } from './components/AutoModelSettings'
import { Conversations } from './components/Conversations'
import { Logs } from './components/Logs'
import { FleetSettings } from './components/FleetSettings'
import { Doctor } from './components/Doctor'
import { Attention } from './components/Attention'
import { Projects } from './components/Projects'
import { NewProject } from './components/NewProject'
import { NewTaskModal } from './components/NewTaskModal'
import type { ComposerSeed } from './components/NewTask'
import { Tasks } from './components/Tasks'
import { TaskThread } from './components/TaskThread'
import { Overview } from './components/Overview'
import { Controller } from './components/Controller'
import { Project as ProjectView } from './components/Project'
import type { ProjectTab } from './components/ProjectTabs'
import { SidebarResizer } from './components/SidebarResizer'
import { DiffPane, DiffPaneResizer } from './components/DiffPane'
import { DiffPaneContext, paneFollows, type DiffPaneApi, type DiffPaneRequest } from './lib/diffpane'
import { hasTauriWindowControls, tauriWindowControls } from './lib/tauri-bridge'
import { AppSettings } from './components/AppSettings'
import { RemoteAccess } from './components/RemoteAccess'
import { RemoteMachines } from './components/RemoteMachines'
import { RoutingModel, type RoutingTab } from './components/RoutingModel'
import { Statistics, type StatisticsTab } from './components/Statistics'
import { QualityReview } from './components/QualityReview'
import {
  isWorking,
  statusAttention,
  statusLabel,
  ProjectDot,
  ProjectTaskCount,
  projectTaskCounts,
  projectWorkState,
  routeForTask,
  taskLabelShort,
  Working
} from './lib/taskview'
import {
  openTasks,
  projectSidebarActive,
  readCollapsedProjects,
  readProjectFilter,
  sidebarProjects,
  writeCollapsedProjects,
  writeProjectFilter,
  type ProjectFilter
} from './lib/sidebartasks'
import { TaskTypeIcon } from './components/TaskTypeIcon'
import { ProjectFilterButton, ProjectRowMenu, TaskRowMenu } from './components/ProjectMenus'
import { holdsProjectOpen } from '@shared/tasks'
import { useUiSettings } from './lib/uisettings'
import { useTarget } from './lib/target'
import {
  isObservedTaskStale,
  noteTaskChangedEvent,
  patchTask,
  reconcileObservedTasksForTarget,
  refreshGate,
  rememberTaskProjects,
  subscribeObservedTasks
} from './lib/refresh'
import { ProjectCompletions } from './lib/projectcompletion'
import { MachinePicker } from './components/MachinePicker'
import { WelcomeTour } from './components/WelcomeTour'
import { completeWelcome, welcomePending } from './lib/welcome'
import { reorderedProjectIds } from './lib/projectorder'
import { PowerActionControl } from './components/PowerActionControl'
import { Scratchpad } from './components/Scratchpad'
import { PillSelect } from './components/Pill'
import { SidebarFooter } from './components/SidebarFooter'

/**
 * The shell.
 *
 * Two strips above the work, in the order an operator needs them: the fleet, so the cost of what is
 * running is never hidden, and the Attention bar, which is empty almost always and takes one
 * keystroke when it is not.
 */

/**
 * Where you are, as an object rather than a flat enum.
 *
 * ⚠️ This was seven sibling views, one of which happened to be called Projects — so a project was a
 * list you visited, not the thing work belongs to. A route that carries a project id is what makes
 * "the project is the unit of work" true of the code and not only of the sidebar.
 */
export type Route =
  | { kind: 'scratchpad'; projectId: string | null }
  | { kind: 'overview'; page: 'dashboard' | 'controller' }
  /**
   * ⚠️ `taskId` rides on the route rather than living in the Tasks list. The Thread tab is a
   * destination, so Back has to be able to return to a *task* and not merely to a tab that has
   * forgotten which one it was showing.
   */
  | { kind: 'project'; id: string; tab: ProjectTab; taskId?: string }
  /**
   * ⚠️ Temporary, and it removes itself. `tasks.project_id` is nullable, so a database can already
   * hold work that belongs to no project - and in a sidebar built out of projects, that work would
   * simply be unreachable. This entry appears only while such tasks exist and disappears the moment
   * the last one is given a home, which is what the require-a-project migration does.
   */
  | { kind: 'unassigned'; taskId?: string }
  /**
   * ⚠️ `tab` rides on the route for the same reason `taskId` does on a project: a tab is a
   * destination, so Back has to return to the one you were reading rather than to whichever the
   * page opens on. ⛔ Cost is no longer its own page — it is the cost axis of the routing model and
   * lives under it, which is where it was always being read from.
   */
  | { kind: 'analytics'; page: 'routing-model'; tab: RoutingTab }
  | { kind: 'analytics'; page: 'statistics'; tab: StatisticsTab }
  /**
   * ⚠️ `taskId` for the same reason the project route carries one: every row of this page is a task,
   * and a page whose rows cannot be opened is a report rather than a control surface. It has no tab
   * of its own — the buckets are a filter over one table, not four destinations.
   */
  | { kind: 'analytics'; page: 'quality-review'; taskId?: string }
  /**
   * ⚠️ `taskId` so a run in the fleet-wide conversation list has somewhere to go. It cannot route
   * into a project tab, because the conversation it came from may belong to a different project
   * than the one that is open — or to none. The thread renders here and Back returns to the list.
   */
  | { kind: 'history'; page: 'conversations' | 'logs'; taskId?: string }
  | { kind: 'settings'; page: 'workers' | 'auto-model' | 'global' }

/** A notification click, for a task on the computer this App is showing. */
export interface OpenTaskRequest {
  taskId: string
  targetId: string
  at: number
}

function pruneClosedTasks(tasks: Task[]): Task[] {
  let pruned: Task[] | null = null
  for (let i = 0; i < tasks.length; i += 1) {
    const t = tasks[i]
    if (t && (t.deletedAt !== null || t.status === 'completed' || t.status === 'cancelled')) {
      pruned = pruned ?? tasks.slice(0, i)
    } else if (pruned && t) {
      pruned.push(t)
    }
  }
  return pruned ?? tasks
}

function ClockedFleetStrip(props: Omit<React.ComponentProps<typeof FleetStrip>, 'now'>): React.JSX.Element {
  const now = useNow()
  return <FleetStrip {...props} now={now} />
}

function ClockedAttention(props: Omit<React.ComponentProps<typeof Attention>, 'now'>): React.JSX.Element {
  const now = useNow()
  return <Attention {...props} now={now} />
}

function ClockedController(): React.JSX.Element {
  const now = useNow()
  return <Controller now={now} />
}

function ClockedRoutingModel(props: Omit<React.ComponentProps<typeof RoutingModel>, 'now'>): React.JSX.Element {
  const now = useNow()
  return <RoutingModel {...props} now={now} />
}

function ClockedLogs(): React.JSX.Element {
  const now = useNow()
  return <Logs now={now} />
}

function ClockedGlobalSettings(props: Omit<React.ComponentProps<typeof GlobalSettings>, 'now'>): React.JSX.Element {
  const now = useNow()
  return <GlobalSettings {...props} now={now} />
}

export function App({
  openTask,
  onOpenTaskHandled
}: {
  openTask: OpenTaskRequest | null
  onOpenTaskHandled: () => void
}): React.JSX.Element {
  useUiSettings()
  const { active: target } = useTarget()
  const info = useAppInfo()
  const update = useUpdateStatus()
  const status = useDaemonStatus()
  const connected = status.state === 'connected'
  const { fleet, refresh, applyWorker } = useFleet(connected)
  const counts = fleetCounts(fleet)
  const qualityBatchRunning = useQualityBatchRunning(connected)
  const [route, setRouteNow] = useState<Route>({ kind: 'overview', page: 'dashboard' })
  /**
   * Where you have been, and where you came back from.
   *
   * ⚠️ Kept here rather than in the URL because there is no URL: this is an Electron window with a
   * single renderer, so Back has to mean "the last thing this pane showed" or it means nothing. Tab
   * changes inside a project push too - a person who opened Cost from Tasks expects Back to return
   * to Tasks, not to leave the project entirely.
   */
  const [past, setPast] = useState<Route[]>([])
  const [future, setFuture] = useState<Route[]>([])

  const setRoute = useCallback(
    (next: Route) => {
      setPast((p) => [...p.slice(-49), route])
      // A new destination ends the forward story, the way every browser has always worked.
      setFuture([])
      setRouteNow(next)
    },
    [route]
  )

  const goBack = useCallback(() => {
    setPast((p) => {
      const prev = p[p.length - 1]
      if (!prev) return p
      setFuture((f) => [route, ...f])
      setRouteNow(prev)
      return p.slice(0, -1)
    })
  }, [route])

  const goForward = useCallback(() => {
    setFuture((f) => {
      const next = f[0]
      if (!next) return f
      setPast((p) => [...p, route])
      setRouteNow(next)
      return f.slice(1)
    })
  }, [route])
  const [openSession, setOpenSession] = useState<string | null>(null)
  const [keyboard, setKeyboard] = useState(false)
  const showTauriControls = useMemo(() => hasTauriWindowControls(), [])
  const [windowMaximized, setWindowMaximized] = useState(false)
  useEffect(() => {
    if (!showTauriControls) return
    const controls = tauriWindowControls()
    if (!controls) return
    const syncMax = () => {
      void controls.isMaximized().then(setWindowMaximized).catch(() => {})
    }
    syncMax()
    window.addEventListener('resize', syncMax)
    return () => window.removeEventListener('resize', syncMax)
  }, [showTauriControls])
  const [projects, setProjects] = useState<Project[]>([])
  /**
   * ⚠️ Only the sidebar and the project route read these (t901). Every picker reads `projects`, the
   * active list, so nothing new is filed into an archived project from this window.
   */
  const [archivedProjects, setArchivedProjects] = useState<Project[]>([])
  const [projectFilter, setProjectFilter] = useState<ProjectFilter>(readProjectFilter)
  const [projectMenu, setProjectMenu] = useState<{ id: string; x: number; y: number } | null>(null)
  const [taskMenu, setTaskMenu] = useState<{ id: string; x: number; y: number } | null>(null)
  const [draggedProjectId, setDraggedProjectId] = useState<string | null>(null)
  const [projectDrop, setProjectDrop] = useState<{ id: string; after: boolean } | null>(null)
  const [resources, setResources] = useState<ResourceAvailability[]>([])
  const [tasks, setTasks] = useState<Task[]>([])
  const [taskSnapshotReady, setTaskSnapshotReady] = useState(false)
  const taskSnapshotReadyRef = useRef(false)
  const projectCompletions = useRef(new ProjectCompletions())
  const completionSnapshotLoaded = useRef(false)
  const [completedProjects, setCompletedProjects] = useState<Set<string>>(new Set())
  const { tasksByProject, unassignedTasks } = useMemo(() => {
    const byProject = new Map<string, Task[]>()
    const unassigned: Task[] = []
    for (const task of tasks) {
      if (task.projectId === null) {
        unassigned.push(task)
      } else {
        const list = byProject.get(task.projectId)
        if (list) list.push(task)
        else byProject.set(task.projectId, [task])
      }
    }
    return { tasksByProject: byProject, unassignedTasks: unassigned }
  }, [tasks])
  const orphanTasks = unassignedTasks.length
  const snapshotGate = useRef(refreshGate())
  const metadataGate = useRef(refreshGate())
  const snapshotRunning = useRef(false)
  const taskPatches = useRef(new Map<string, Task>())
  const resourcePatches = useRef(new Map<string, ResourceAvailability>())
  const [pendingDeliveries, setPendingDeliveries] = useState<PullRequestDelivery[]>([])
  const deliveriesByProject = useMemo(() => {
    const byProject = new Map<string, PullRequestDelivery[]>()
    for (const d of pendingDeliveries) {
      const list = byProject.get(d.projectId)
      if (list) list.push(d)
      else byProject.set(d.projectId, [d])
    }
    return byProject
  }, [pendingDeliveries])
  const [activePrBadgeProjectId, setActivePrBadgeProjectId] = useState<string | null>(null)
  /**
   * Projects whose task list is folded away (t479, t901). ⚠️ Read once; written on every toggle.
   * The set holds the *collapsed* ones so a project seen for the first time is open.
   */
  const [collapsedProjects, setCollapsedProjects] = useState<Set<string>>(() => readCollapsedProjects())
  const toggleProjectTasks = useCallback((projectId: string) => {
    setCollapsedProjects((cur) => {
      const next = new Set(cur)
      if (next.has(projectId)) next.delete(projectId)
      else next.add(projectId)
      writeCollapsedProjects(next)
      return next
    })
  }, [])
  /**
   * The add-project wizard, which is chrome rather than a route.
   *
   * ⚠️ Held here rather than in the sidebar because both the sidebar's `+` and the Projects panel's
   * button open the same one, and a modal that two places can open needs one piece of state or it
   * can be opened twice.
   */
  const [addingProject, setAddingProject] = useState(false)
  const [addingTask, setAddingTask] = useState(false)
  const [showWelcome, setShowWelcome] = useState(welcomePending)
  const [newTaskProjectId, setNewTaskProjectId] = useState<string | undefined>()
  /** A scratchpad card the composer was opened to file (t994); cleared by every other opening. */
  const [newTaskSeed, setNewTaskSeed] = useState<ComposerSeed | undefined>()
  const [sidebarHidden, setSidebarHidden] = useState(false)

  /**
   * The Diff pane, which is a column of this grid and not a route.
   *
   * ⛔ Owned here for the same reason the composer is: it is one pane at the right of the whole
   * window, and `TaskThread` — which opens it — is mounted from four routes. It follows the route
   * (`paneFollows`, `lib/diffpane.ts`): the moment the route stops naming the task it was opened
   * for, it closes, so a diff is never read beside a thread it does not belong to. Opening it is not
   * a history entry; Back leaves the task, and that closes it.
   */
  const [diffRequest, setDiffRequest] = useState<DiffPaneRequest | null>(null)
  const routeTaskId = 'taskId' in route ? (route.taskId ?? null) : null
  useEffect(() => {
    if (diffRequest !== null && !paneFollows(diffRequest, routeTaskId)) setDiffRequest(null)
  }, [diffRequest, routeTaskId])
  const diffPane = useMemo<DiffPaneApi>(
    () => ({ request: diffRequest, open: setDiffRequest, close: () => setDiffRequest(null) }),
    [diffRequest]
  )

  const refreshMetadata = useCallback(async () => {
    if (!connected) return
    await metadataGate.current.run(async () => {
      const [active, archived, deliveries] = await Promise.all([
        rpc('project.list'), rpc('project.listArchived'), rpc('delivery.pending').catch(() => [])
      ])
      setProjects(active); setArchivedProjects(archived); setPendingDeliveries(deliveries)
    })
  }, [connected])

  const refreshProjects = useCallback(async () => {
    if (!connected) return
    await snapshotGate.current.run(async () => {
      snapshotRunning.current = true
      taskPatches.current.clear(); resourcePatches.current.clear()
      try {
        const [resources, all] = await Promise.all([
          rpc('resource.list'),
          rpc('task.list', { completedLimit: 0 })
        ])
        let merged = all
        for (const task of taskPatches.current.values()) merged = patchTask(merged, task)
        rememberTaskProjects(merged, true, target.id)
        setCompletedProjects(projectCompletions.current.observe(merged, !completionSnapshotLoaded.current))
        completionSnapshotLoaded.current = true
        setTasks(pruneClosedTasks(merged))
        taskSnapshotReadyRef.current = true
        setTaskSnapshotReady(true)
        const byId = new Map(resources.map((r) => [r.resource.id, r]))
        for (const [id, r] of resourcePatches.current) byId.set(id, r)
        setResources([...byId.values()])
        await refreshMetadata()
      } finally {
        snapshotRunning.current = false
        taskPatches.current.clear(); resourcePatches.current.clear()
      }
    })
  }, [connected, refreshMetadata, target.id])


  useEffect(() => {
    if (!activePrBadgeProjectId) return
    const handleClickOutside = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null
      if (!target?.closest('.project-pr-badge') && !target?.closest('.project-dot--pending_pr')) {
        setActivePrBadgeProjectId(null)
      }
    }
    window.addEventListener('click', handleClickOutside)
    return () => window.removeEventListener('click', handleClickOutside)
  }, [activePrBadgeProjectId])

  const connectedKey = status.state === 'connected' ? `${status.pid}:${status.connectedAt}` : null
  useEffect(() => {
    if (connectedKey) void refreshProjects()
  }, [connectedKey, refreshProjects])

  const openNewTask = useCallback(
    (projectId?: string, seed?: ComposerSeed) => {
      // ⚠️ An archived project is not offered for new work (t901), so its own Tasks tab opens the
      // composer unscoped rather than preset to a project the picker does not list.
      setNewTaskProjectId(projectId && projects.some((p) => p.id === projectId) ? projectId : undefined)
      setNewTaskSeed(seed)
      setAddingTask(true)
    },
    [projects]
  )

  /**
   * Opening a task from outside its project — the Attention bar's Answer…/View…,
   * a cross-link, a notification — lands on the task's own project thread.
   *
   * ⛔ Never the Unassigned list for a task that has a home (t699): Back from
   * there returns to a list of project-less tasks this task is not on, with no
   * way back to its project view. The cached list answers first; when it has
   * not loaded or caught up yet, the daemon is asked rather than stranding the
   * task under Unassigned.
   */
  const openTaskById = useCallback((taskId: string) => {
    const cached = tasks.find((t) => t.id === taskId)
    if (cached) {
      setRoute(routeForTask(cached))
      return
    }
    void rpc('task.get', { id: taskId })
      .then((got) => setRoute(got ? routeForTask(got.task) : { kind: 'unassigned', taskId }))
      .catch(() => setRoute({ kind: 'unassigned', taskId }))
  }, [tasks, setRoute])

  useEffect(() => {
    const openFromTasks = (event: Event) =>
      openNewTask((event as CustomEvent<{ projectId?: string }>).detail?.projectId)
    window.addEventListener('warmstart:new-task', openFromTasks)
    return () => window.removeEventListener('warmstart:new-task', openFromTasks)
  }, [openNewTask])

  useEffect(() => {
    return subscribeObservedTasks((observed, startedAtSeq, reqTarget) => {
      if (reqTarget !== target.id || !taskSnapshotReadyRef.current || snapshotRunning.current) return
      const fresh = observed.filter((t) => !isObservedTaskStale(t.id, startedAtSeq, reqTarget))
      if (fresh.length === 0) return
      setCompletedProjects(projectCompletions.current.observe(fresh, false))
      setTasks((prev) => pruneClosedTasks(reconcileObservedTasksForTarget(prev, fresh, startedAtSeq, reqTarget).tasks))
    })
  }, [target.id])

  useDaemonEvents((event) => {
    if (event.type === 'task.changed') {
      noteTaskChangedEvent(event.task.id, target.id)
      rememberTaskProjects([event.task], false, target.id)
      setCompletedProjects(projectCompletions.current.observe([event.task], !completionSnapshotLoaded.current))
      if (snapshotRunning.current) taskPatches.current.set(event.task.id, event.task)
      setTasks((prev) => pruneClosedTasks(patchTask(prev, event.task)))
    } else if (event.type === 'resource.changed') {
      if (snapshotRunning.current) resourcePatches.current.set(event.availability.resource.id, event.availability)
      setResources((prev) => [...prev.filter((r) => r.resource.id !== event.availability.resource.id), event.availability])
    } else if (event.type === 'project.changed') {
      // Reconcile membership/order, including soft deletion, without reading task history.
      void refreshMetadata()
    }
  })

  useEffect(() => {
    const handleRefresh = () => void refreshProjects()
    window.addEventListener('warmstart:refresh-projects', handleRefresh)
    return () => window.removeEventListener('warmstart:refresh-projects', handleRefresh)
  }, [refreshProjects])

  /**
   * Clicking a notification opens the task it was about.
   *
   * ⚠️ The notifier itself lives in `Root`, so it survives a switch between computers; `Root` has
   * already switched this window to the right one, and the request waits here until the task list
   * that can resolve it has loaded.
   */
  useEffect(() => {
    if (!openTask) return
    const task = tasks.find((t) => t.id === openTask.taskId)
    if (task) {
      onOpenTaskHandled()
      setRoute(routeForTask(task))
      return
    }
    if (!taskSnapshotReady) return
    onOpenTaskHandled()
    void rpc('task.get', { id: openTask.taskId })
      .then((got) => setRoute(got ? routeForTask(got.task) : { kind: 'unassigned', taskId: openTask.taskId }))
      .catch(() => setRoute({ kind: 'unassigned', taskId: openTask.taskId }))
  }, [openTask, tasks, taskSnapshotReady, setRoute, onOpenTaskHandled])

  /**
   * ⛔ Re-reads the data, never reloads the window. A reload would drop every open terminal's
   * scrollback and the route you were standing on, to fix a problem that is only ever a stale fetch.
   */
  const [refreshing, setRefreshing] = useState(false)
  const reload = useCallback(async () => {
    setRefreshing(true)
    try {
      await Promise.all([refresh(), refreshProjects()])
    } finally {
      setRefreshing(false)
    }
  }, [refresh, refreshProjects])

  const [zoom, setZoom] = useState(readZoomFactor)

  const changeZoom = useCallback((delta: number) => {
    setZoom((prev) => {
      const next = clampZoom(prev + delta)
      applyZoomFactor(next)
      writeZoomFactor(next)
      return next
    })
  }, [])

  const resetZoom = useCallback(() => {
    setZoom(() => {
      applyZoomFactor(DEFAULT_ZOOM)
      writeZoomFactor(DEFAULT_ZOOM)
      return DEFAULT_ZOOM
    })
  }, [])

  const zoomIn = useCallback(() => changeZoom(ZOOM_STEP), [changeZoom])
  const zoomOut = useCallback(() => changeZoom(-ZOOM_STEP), [changeZoom])

  useEffect(() => {
    applyZoomFactor(zoom)
  }, [zoom])

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey) {
        if (e.key === '=' || e.key === '+') {
          e.preventDefault()
          zoomIn()
        } else if (e.key === '-' || e.key === '_') {
          e.preventDefault()
          zoomOut()
        } else if (e.key === '0') {
          e.preventDefault()
          resetZoom()
        }
      }
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [zoomIn, zoomOut, resetZoom])

  const liveSessions = useMemo(
    () => fleet.flatMap((f) => f.sessions.filter((s) => !sessionEnded(s.state))),
    [fleet]
  )
  const listedProjects = useMemo(
    () => sidebarProjects(projects, archivedProjects, projectFilter),
    [projects, archivedProjects, projectFilter]
  )
  const menuProject = projectMenu
    ? [...projects, ...archivedProjects].find((p) => p.id === projectMenu.id) ?? null
    : null
  const menuTask = taskMenu ? tasks.find((t) => t.id === taskMenu.id) ?? null : null

  return (
    <DiffPaneContext.Provider value={diffPane}>
    <div className={`shell${sidebarHidden ? ' shell--sidebar-hidden' : ''}${diffRequest ? ' shell--diffpane' : ''}`}>
      {menuProject && projectMenu && (
        <ProjectRowMenu
          key={`${projectMenu.id}:${projectMenu.x}:${projectMenu.y}`}
          project={menuProject}
          at={projectMenu}
          openTasks={(tasksByProject.get(menuProject.id) ?? []).filter((t) => holdsProjectOpen(t)).length}
          onClose={() => setProjectMenu(null)}
          onDone={refreshProjects}
          onDeleted={() => {
            // A deleted project's page has nothing left to show; go where the fleet is.
            if (route.kind === 'project' && route.id === menuProject.id) setRoute({ kind: 'overview', page: 'dashboard' })
          }}
        />
      )}
      {menuTask && taskMenu && (
        <TaskRowMenu
          key={`${taskMenu.id}:${taskMenu.x}:${taskMenu.y}`}
          task={menuTask}
          at={taskMenu}
          onClose={() => setTaskMenu(null)}
          onDone={refreshProjects}
        />
      )}
      {/*
        The window's caption area, which this app draws itself.

        ⛔ There is no second title bar under this one. `captionOptions` in `main/titlebar.ts`
        hides the native one and leaves only the platform's window buttons, overlaid at the right —
        so everything here has to stay inside `env(titlebar-area-*)`, and every control needs
        `-webkit-app-region: no-drag` or the strip's drag region swallows its clicks.
      */}
      <header
        className={`titlebar${showTauriControls ? ' titlebar--tauri' : ''}`}
        data-tauri-drag-region={showTauriControls ? '' : undefined}
      >
        <div className="titlebar-nav">
          <IconButton
            label={sidebarHidden ? 'Show panel' : 'Hide panel'}
            disabled={false}
            onClick={() => setSidebarHidden((v) => !v)}
          >
            <path d="M2.5 3 H13.5 V13 H2.5 Z" />
            <path d={sidebarHidden ? 'M6.5 3 V13' : 'M6.5 3 V13 M6.5 8 H2.5'} />
          </IconButton>
          <IconButton label="Back" disabled={past.length === 0} onClick={goBack}>
            <path d="M10 3 L5 8 L10 13" />
          </IconButton>
          <IconButton label="Forward" disabled={future.length === 0} onClick={goForward}>
            <path d="M6 3 L11 8 L6 13" />
          </IconButton>
          <IconButton
            label="Refresh"
            disabled={!connected || refreshing}
            onClick={() => void reload()}
          >
            <path d="M13 8a5 5 0 1 1-1.6-3.7" />
            <path d="M13 2.5 L13 5.2 L10.3 5.2" />
          </IconButton>
          <IconButton label="Zoom out (Ctrl -)" disabled={zoom <= MIN_ZOOM} onClick={zoomOut}>
            <circle cx="6.5" cy="6.5" r="4" />
            <path d="M9.5 9.5 L13.5 13.5" />
            <path d="M4.5 6.5 L8.5 6.5" />
          </IconButton>
          {/* Always shown, at a fixed position, so it never pops up under the cursor mid zoom-click. */}
          <button
            className="zoom-badge"
            title="Reset zoom (Ctrl 0)"
            disabled={zoom === DEFAULT_ZOOM}
            onClick={resetZoom}
          >
            {Math.round(zoom * 100)}%
          </button>
          <IconButton label="Zoom in (Ctrl +)" disabled={zoom >= MAX_ZOOM} onClick={zoomIn}>
            <circle cx="6.5" cy="6.5" r="4" />
            <path d="M9.5 9.5 L13.5 13.5" />
            <path d="M4.5 6.5 L8.5 6.5" />
            <path d="M6.5 4.5 L6.5 8.5" />
          </IconButton>
        </div>
        <span className="titlebar-name">Warmstart</span>
        <PowerActionControl remote={target.kind === 'remote'} />
        <button className="btn titlebar-action" onClick={() => setRoute({
          kind: 'scratchpad', projectId: route.kind === 'project' ? route.id : route.kind === 'scratchpad' ? route.projectId : null
        })}>Scratchpad</button>
        <button
          className="btn btn--primary titlebar-action titlebar-new-task"
          onClick={() => openNewTask(route.kind === 'project' ? route.id : route.kind === 'scratchpad' ? route.projectId ?? undefined : undefined)}
        >
          New task
        </button>
        {showTauriControls && (
          <div className="titlebar-window-controls" aria-label="Window controls">
            <button
              type="button"
              className="titlebar-window-btn"
              title="Minimize"
              aria-label="Minimize"
              onClick={() => void tauriWindowControls()?.minimize()}
            >
              <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                <path d="M1 5 H9" stroke="currentColor" strokeWidth="1" fill="none" />
              </svg>
            </button>
            <button
              type="button"
              className="titlebar-window-btn"
              title={windowMaximized ? 'Restore' : 'Maximize'}
              aria-label={windowMaximized ? 'Restore' : 'Maximize'}
              onClick={() => void tauriWindowControls()?.toggleMaximize().then(setWindowMaximized)}
            >
              {windowMaximized ? (
                <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                  <path d="M2.5 3.5 H7.5 V8.5 H2.5 Z M3.5 3.5 V1.5 H8.5 V6.5 H7.5" stroke="currentColor" strokeWidth="1" fill="none" />
                </svg>
              ) : (
                <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                  <rect x="1.5" y="1.5" width="7" height="7" stroke="currentColor" strokeWidth="1" fill="none" />
                </svg>
              )}
            </button>
            <button
              type="button"
              className="titlebar-window-btn titlebar-window-btn--close"
              title="Close"
              aria-label="Close"
              onClick={() => void tauriWindowControls()?.close()}
            >
              <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
                <path d="M1.5 1.5 L8.5 8.5 M8.5 1.5 L1.5 8.5" stroke="currentColor" strokeWidth="1" fill="none" />
              </svg>
            </button>
          </div>
        )}
      </header>
      <aside className="sidebar">
        {/* ⛔ Above Overview, because it decides what every entry below it is *about*. */}
        <MachinePicker onManage={() => setRoute({ kind: 'settings', page: 'global' })} />
        <nav className="nav-group">
          <h2>Overview</h2>
          <NavItem
            active={route.kind === 'overview' && route.page === 'dashboard'}
            onClick={() => setRoute({ kind: 'overview', page: 'dashboard' })}
          >
            Dashboard
          </NavItem>
          <NavItem
            active={route.kind === 'overview' && route.page === 'controller'}
            onClick={() => setRoute({ kind: 'overview', page: 'controller' })}
          >
            Controller
          </NavItem>
        </nav>

        <nav className="nav-group">
          {/* ⛔ The one control that adds a project sits where the projects are, not three clicks
              away under Settings › Global. Adding a project is the first thing a new install has to
              do and the thing an operator does again every time they start something — putting it
              on a fleet-settings page made it a setting, which it is not. */}
          <div className="nav-group-head">
            <h2>Projects</h2>
            <ProjectFilterButton
              filter={projectFilter}
              onChange={(next) => {
                setProjectFilter(next)
                writeProjectFilter(next)
              }}
            />
            <button
              className="nav-add"
              title="Add a project"
              aria-label="Add a project"
              onClick={() => setAddingProject(true)}
            >
              +
            </button>
          </div>
          {listedProjects.length === 0 ? (
            projectFilter === 'archived' ? (
              <div className="nav-empty">No archived projects</div>
            ) : (
              // ⛔ Not a bare heading. A stranger's first launch has no projects, and a group label
              // with nothing under it reads as something that failed to load.
              <button className="nav-item nav-item--ghost" onClick={() => setAddingProject(true)}>
                No projects yet — add one
              </button>
            )
          ) : (
            listedProjects.map((project) => {
              const archived = project.archivedAt !== null
              const projectTasks = tasksByProject.get(project.id) ?? []
              const projectPendingPrs = deliveriesByProject.get(project.id) ?? []
              const hasPendingPr = projectPendingPrs.length > 0
              const state = projectWorkState(projectTasks, hasPendingPr, completedProjects.has(project.id))
              const counts = projectTaskCounts(projectTasks)
              // ⛔ The tasks this project is in the middle of, listed under it so switching between
              // them is one click here rather than a trip through the Tasks board (t479 for
              // conversations, t901 for every kind). Which ones qualify, and how many fit, is the
              // rule in `openTasks`, not this file's. An archived project holds none that can run.
              const { shown: listed, hidden } = archived
                ? { shown: [], hidden: 0 }
                : openTasks(projectTasks, project.id)
              const listedCount = listed.length + hidden
              const folded = collapsedProjects.has(project.id)
              const openThreadId =
                route.kind === 'project' && route.id === project.id && route.tab === 'thread'
                  ? route.taskId ?? null
                  : null
              return (
                <div
                  key={project.id}
                  className={`nav-item-project-wrapper${projectDrop?.id === project.id ? ` nav-item-project-wrapper--drop-${projectDrop.after ? 'after' : 'before'}` : ''}`}
                  onDragOver={(event) => {
                    // ⚠️ An archived row is not in the order `project.reorder` takes, so it is no target.
                    if (!draggedProjectId || draggedProjectId === project.id || archived) return
                    event.preventDefault()
                    event.dataTransfer.dropEffect = 'move'
                    const row = event.currentTarget.querySelector(':scope > .nav-item')
                    const rect = row?.getBoundingClientRect() ?? event.currentTarget.getBoundingClientRect()
                    setProjectDrop({ id: project.id, after: event.clientY >= rect.top + rect.height / 2 })
                  }}
                  onDrop={(event) => {
                    if (archived) return
                    event.preventDefault()
                    const movedId = draggedProjectId ?? event.dataTransfer.getData('text/plain')
                    const current = projects.map((item) => item.id)
                    const next = reorderedProjectIds(
                      current,
                      movedId,
                      project.id,
                      projectDrop?.id === project.id && projectDrop.after
                    )
                    setDraggedProjectId(null)
                    setProjectDrop(null)
                    if (next.every((id, index) => id === current[index])) return
                    void rpc('project.reorder', { ids: next }).then(setProjects).catch(() => void refreshProjects())
                  }}
                >
                  {/* A listed task owns the selection when its thread is open. Other project tabs and
                      threads retain the project scope cue. */}
                  <NavItem
                    active={projectSidebarActive(route, project.id, listed)}
                    onClick={() => {
                      setCompletedProjects(projectCompletions.current.acknowledge(project.id))
                      setRoute({ kind: 'project', id: project.id, tab: 'tasks' })
                    }}
                    className={archived ? 'nav-item--archived' : undefined}
                    title={archived ? `${project.name} (archived)` : undefined}
                    onContextMenu={(event) => {
                      event.preventDefault()
                      setProjectMenu({ id: project.id, x: event.clientX, y: event.clientY })
                    }}
                    draggable={!archived}
                    onDragStart={(event) => {
                      setDraggedProjectId(project.id)
                      event.dataTransfer.effectAllowed = 'move'
                      event.dataTransfer.setData('text/plain', project.id)
                    }}
                    onDragEnd={() => {
                      setDraggedProjectId(null)
                      setProjectDrop(null)
                    }}
                  >
                    <ProjectDot
                      state={state}
                      folded={folded}
                      collapsible={listedCount > 0}
                      onClick={(e) => {
                        e.stopPropagation()
                        if (state === 'pending_pr') {
                          setActivePrBadgeProjectId((cur) => (cur === project.id ? null : project.id))
                        }
                        if (listedCount > 0) {
                          toggleProjectTasks(project.id)
                        }
                      }}
                      onKeyDown={
                        listedCount > 0
                          ? (e) => {
                              if (e.key === 'Enter' || e.key === ' ') {
                                e.preventDefault()
                                e.stopPropagation()
                                if (state === 'pending_pr') {
                                  setActivePrBadgeProjectId((cur) => (cur === project.id ? null : project.id))
                                }
                                toggleProjectTasks(project.id)
                              }
                            }
                          : undefined
                      }
                    />
                    <span className="nav-project-name">{project.name}</span>
                    <ProjectTaskCount counts={counts} />
                  </NavItem>
                  {!folded &&
                    listed.map((task) => (
                      <button
                        key={task.id}
                        type="button"
                        className={`nav-item nav-item--task${openThreadId === task.id ? ' nav-item--active' : ''}`}
                        data-kind={task.kind}
                        data-attention={statusAttention(task) ?? undefined}
                        title={`t${task.seq} · ${task.title} — ${statusLabel(task)}`}
                        onClick={() => setRoute({ kind: 'project', id: project.id, tab: 'thread', taskId: task.id })}
                        onContextMenu={(event) => {
                          // Rename without opening the thread (t906).
                          event.preventDefault()
                          setTaskMenu({ id: task.id, x: event.clientX, y: event.clientY })
                        }}
                      >
                        <TaskTypeIcon task={task} />
                        <span className="nav-task-title">{taskLabelShort(task, 48)}</span>
                        {isWorking(task) && <Working />}
                      </button>
                    ))}
                  {!folded && hidden > 0 && (
                    <button
                      type="button"
                      className="nav-item nav-item--task nav-item--more"
                      title={`${hidden} more unfinished ${hidden === 1 ? 'task' : 'tasks'} on the Tasks board`}
                      onClick={() => setRoute({ kind: 'project', id: project.id, tab: 'tasks' })}
                    >
                      <span className="nav-task-title">{hidden} more…</span>
                    </button>
                  )}
                  {activePrBadgeProjectId === project.id && hasPendingPr && (
                    <div
                      className="project-pr-badge"
                      role="alert"
                      onClick={(e) => {
                        e.stopPropagation()
                        setActivePrBadgeProjectId(null)
                        setRoute({ kind: 'overview', page: 'dashboard' })
                      }}
                      title="View in Overview → Dashboard"
                    >
                      <span className="project-pr-badge-dot" aria-hidden />
                      <div className="project-pr-badge-content">
                        <span className="project-pr-badge-title">
                          {projectPendingPrs.length === 1
                            ? 'Pending PR in this project'
                            : `${projectPendingPrs.length} pending PRs in this project`}
                        </span>
                        <span className="project-pr-badge-link">Overview &rarr; Dashboard</span>
                      </div>
                    </div>
                  )}
                </div>
              )
            })
          )}
          {orphanTasks > 0 && (
            <NavItem
              active={route.kind === 'unassigned'}
              onClick={() => setRoute({ kind: 'unassigned' })}
            >
              <ProjectDot state={projectWorkState(unassignedTasks)} />
              <span>Unassigned</span>
              <span className="nav-count num">{orphanTasks}</span>
            </NavItem>
          )}
        </nav>

        {/* Utility destinations stay at the foot of a spare sidebar, but remain after the project
            list in normal scroll order when there is not enough vertical space. */}
        <div className="sidebar-bottom">
          <SidebarFooter
            route={route}
            counts={counts}
            qualityBatchRunning={qualityBatchRunning}
            onNavigate={setRoute}
          />
        </div>
      </aside>

      <SidebarResizer />

      {connected && showWelcome && (
        <WelcomeTour
          onClose={() => { completeWelcome(); setShowWelcome(false) }}
          onAddProject={() => setAddingProject(true)}
          onWorkers={() => setRoute({ kind: 'settings', page: 'workers' })}
          onNewTask={() => openNewTask()}
        />
      )}

      {/* ⛔ Rendered at the shell, not inside whichever panel opened it. It is modal over the whole
          window, and a project created from the sidebar has to land the operator in the new project
          whatever they were looking at when they pressed `+`. */}
      {addingProject && (
        <NewProject
          onClose={() => setAddingProject(false)}
          onCreated={(project) => {
            setAddingProject(false)
            void refreshProjects()
            setRoute({ kind: 'project', id: project.id, tab: 'tasks' })
          }}
        />
      )}
      {addingTask && (
        <NewTaskModal
          projects={projects}
          fleet={fleet}
          preselectedProjectId={newTaskProjectId}
          seed={newTaskSeed}
          onClose={() => setAddingTask(false)}
          onDone={refreshProjects}
        />
      )}

      <main className="main">
        {/* ⛔ The strip stays presentation-only — it is drawn from `fleet` and a clock and nothing
            else — so the one call it can make is passed in rather than reached for. The reading
            comes back as a `quota.changed` event the fleet subscription already handles, which is
            why nothing here is done with the result. */}
        <ClockedFleetStrip fleet={fleet} onProbe={(id) => rpc('worker.probe', { id })} />
        {connected && <ClockedAttention tasks={tasks} ready={taskSnapshotReady} onOpenTask={openTaskById} />}

        <div className="content">
          {!connected ? (
            <DaemonNotice status={status} remoteLabel={target.kind === 'remote' ? target.label : null} />
          ) : (
            <RouteErrorBoundary
              resetKey={JSON.stringify(route)}
              onRecover={() => setRoute({ kind: 'overview', page: 'dashboard' })}
            >
              {route.kind === 'overview' && route.page === 'dashboard' ? (
            <Overview />
          ) : route.kind === 'overview' && route.page === 'controller' ? (
            <ClockedController />
          ) : route.kind === 'analytics' && route.page === 'routing-model' ? (
            <ClockedRoutingModel
              tab={route.tab}
              // ⚠️ `setRouteNow`, not `setRoute`: switching tab inside a page is a move, and pushing
              // every one onto history would make Back walk the tabs instead of leaving the page.
              setTab={(tab) => setRouteNow({ kind: 'analytics', page: 'routing-model', tab })}
              onOpenQualityReview={() => setRoute({ kind: 'analytics', page: 'quality-review' })}
            />
          ) : route.kind === 'analytics' && route.page === 'statistics' ? (
            <Statistics
              tab={route.tab}
              // ⚠️ `setRouteNow`, exactly as Routing Model does: a tab is a move inside a page, and
              // pushing every one onto history would make Back walk the tabs instead of leaving.
              setTab={(tab) => setRouteNow({ kind: 'analytics', page: 'statistics', tab })}
              onOpenQualityReview={() => setRoute({ kind: 'analytics', page: 'quality-review' })}
            />
          ) : route.kind === 'analytics' && route.page === 'quality-review' ? (
            route.taskId ? (
              <TaskThread
                taskId={route.taskId}
                fleet={fleet}
                onBack={() => setRoute({ kind: 'analytics', page: 'quality-review' })}
                backLabel="Quality Review"
                onOpenTask={(taskId) => setRoute({ kind: 'analytics', page: 'quality-review', taskId })}
              />
            ) : (
              <QualityReview
                projects={projects}
                onOpenTask={(taskId) => setRoute({ kind: 'analytics', page: 'quality-review', taskId })}
                onOpenStatistics={() =>
                  setRoute({ kind: 'analytics', page: 'statistics', tab: 'quality' })
                }
              />
            )
          ) : route.kind === 'unassigned' ? (
            route.taskId ? (
              <TaskThread
                taskId={route.taskId}
                fleet={fleet}
                onBack={() => setRoute({ kind: 'unassigned' })}
                backLabel="Unassigned"
                onOpenTask={openTaskById}
              />
            ) : (
              <div className="stack">
                <div className="notice">
                  These tasks belong to no project, so they get no workspace and no branch. Give each
                  one a project — this list disappears when the last of them has a home.
                </div>
                <Tasks
                  projects={projects}
                  fleet={fleet}
                  onOpenTask={openTaskById}
                />
              </div>
            )
          ) : route.kind === 'history' && route.page === 'conversations' ? (
            route.taskId ? (
              <TaskThread
                taskId={route.taskId}
                fleet={fleet}
                onBack={() => setRoute({ kind: 'history', page: 'conversations' })}
                backLabel="Conversations"
                onOpenTask={(taskId) => setRoute({ kind: 'history', page: 'conversations', taskId })}
              />
            ) : (
              // ⛔ The same component the project tab renders, with no project. See
              // Conversations.tsx: one table, two scopes.
              <Conversations
                onOpenTask={(taskId) => setRoute({ kind: 'history', page: 'conversations', taskId })}
              />
            )
          ) : route.kind === 'history' && route.page === 'logs' ? (
            <ClockedLogs />
          ) : route.kind === 'settings' && route.page === 'workers' ? (
            <Workers fleet={fleet} refresh={refresh} applyWorker={applyWorker} />
          ) : route.kind === 'settings' && route.page === 'auto-model' ? (
            <AutoModelSettings fleet={fleet} refresh={refresh} />
          ) : route.kind === 'settings' && route.page === 'global' ? (
            <ClockedGlobalSettings
              projects={projects}
              resources={resources}
              refreshProjects={refreshProjects}
              onAddProject={() => setAddingProject(true)}
              remoteMachineLabel={target.kind === 'remote' ? target.label : null}
            />
          ) : route.kind === 'scratchpad' ? (
            <section>
              <header className="composer-head">
                <h2>Scratchpad</h2>
                <PillSelect ariaLabel="Scratchpad project" label={projects.find((p) => p.id === route.projectId)?.name ?? 'Global'}
                  value={route.projectId ?? ''}
                  options={[{ value: '', label: 'Global', hint: 'Notes without an associated project' },
                    ...projects.map((p) => ({ value: p.id, label: p.name }))]}
                  onChange={(id) => setRoute({ kind: 'scratchpad', projectId: id || null })} />
              </header>
              {route.projectId !== null && !projects.some((p) => p.id === route.projectId) ?
                <p className="dim">Choose an active project or Global to open its notes.</p> : <Scratchpad key={`${target.id}:${route.projectId ?? 'global'}`}
                project={projects.find((p) => p.id === route.projectId) ?? null} projects={projects}
                composeFrom={(seed) => openNewTask(route.projectId ?? undefined, seed)}
                onOpenTask={(id) => {
                  const task = tasks.find((t) => t.id === id)
                  if (task) setRoute(routeForTask(task))
                }} />}
            </section>
          ) : route.kind === 'project' ? (
            <ProjectRoute
              route={route}
              setRoute={setRoute}
              projects={projects}
              archivedProjects={archivedProjects}
              resources={resources}
              refreshProjects={refreshProjects}
              pendingDeliveries={pendingDeliveries}
              fleet={fleet}
              keyboard={keyboard}
              setKeyboard={setKeyboard}
              openSession={openSession}
              setOpenSession={setOpenSession}
              composeFrom={(seed) => openNewTask(route.id, seed)}
            />
          ) : null}
            </RouteErrorBoundary>
          )}
        </div>
      </main>

      {/* ⛔ Two more grid columns, drawn only while a request is open, so a closed pane costs the
          layout nothing and `.main` keeps its flexible column either way. */}
      {diffRequest && (
        <>
          <DiffPaneResizer />
          <DiffPane request={diffRequest} onClose={() => setDiffRequest(null)} />
        </>
      )}

      {/* ⛔ Its own grid row, spanning every column, so it reads as one line under the whole
          window rather than stopping at the sidebar's edge - a resizable sidebar means that edge
          moves, and a status bar that only covered `.main` left a seam where its border met the
          sidebar's instead of running the full width. */}
      <footer className="statusbar">
        <span>
          <span className={`dot ${connected ? 'dot--ok' : 'dot--down'}`} />
          {status.state === 'connected'
            ? status.remote
              ? `${status.remote.label} · ${status.remote.url} · Warmstart ${status.version}`
              : `orchestratord · pid ${status.pid} · 127.0.0.1:${status.port}`
            : status.state === 'error'
              ? `orchestratord: ${status.message}`
              : `orchestratord: ${status.state}`}
        </span>
        <span className="statusbar-spacer" />
        <span
          className="num"
          title={`${counts.running} running · ${counts.active} active · ${counts.total} total worker${counts.total === 1 ? '' : 's'}`}
        >
          {counts.running}/{counts.active}/{counts.total} worker{counts.total === 1 ? '' : 's'} · {liveSessions.length} session
          {liveSessions.length === 1 ? '' : 's'}
        </span>
        <span>{info?.platform}</span>
        <span className="num">v{info?.version ?? (status.state === 'connected' ? status.version : '…')}</span>
        {update?.phase === 'downloaded' && update.version && (
          <button
            type="button"
            className="statusbar-update"
            title={update.message ?? `Warmstart ${update.version} is ready to install`}
            onClick={() => void window.agentyard.showDownloadedUpdate()}
          >
            ↓ v{update.version}
          </button>
        )}
      </footer>
    </div>
    </DiffPaneContext.Provider>
  )
}

type GlobalTab = 'notice' | 'status' | 'fleet' | 'behavior' | 'remote'

function GlobalSettings({
  now,
  projects,
  resources,
  refreshProjects,
  onAddProject,
  remoteMachineLabel
}: {
  now: number
  projects: Project[]
  resources: ResourceAvailability[]
  refreshProjects: () => Promise<void>
  onAddProject: () => void
  remoteMachineLabel: string | null
}): React.JSX.Element {
  // Opening Global always returns to the controls people change; status panels remain one click away.
  const [tab, setTab] = useState<GlobalTab>('fleet')
  const tabs: Array<{ id: GlobalTab; label: string }> = [
    { id: 'notice', label: 'Notice' },
    { id: 'status', label: 'Status' },
    { id: 'fleet', label: 'Fleet settings' },
    { id: 'behavior', label: 'App behavior' },
    { id: 'remote', label: 'Remote connection' }
  ]
  return (
    <section className="global-settings">
      <header className="page-head">
        <div>
          <h1>Global settings</h1>
          <p>Fleet-wide controls, this app&apos;s behavior, and remote access.</p>
        </div>
      </header>
      <nav className="tabs global-settings-tabs" aria-label="Global settings">
        {tabs.map((item) => (
          <button
            key={item.id}
            className={`tab${tab === item.id ? ' tab--active' : ''}`}
            aria-current={tab === item.id ? 'page' : undefined}
            onClick={() => setTab(item.id)}
          >
            {item.label}
          </button>
        ))}
      </nav>
      {tab === 'notice' && <Doctor now={now} view="notice" />}
      {tab === 'status' && <>
        <Doctor now={now} view="status" />
        <Projects projects={projects} resources={resources} refresh={refreshProjects} onAdd={onAddProject} />
      </>}
      {tab === 'fleet' && (
        <div className="panel">
          <header className="panel-head"><div><h2>Fleet settings</h2><p className="panel-sub">Defaults every project and session inherits.</p></div></header>
          <FleetSettings />
        </div>
      )}
      {tab === 'behavior' && <AppSettings />}
      {tab === 'remote' && <>
        <RemoteAccess machineLabel={remoteMachineLabel} />
        <RemoteMachines />
      </>}
    </section>
  )
}

/** A 20px square of chrome. Labelled for screen readers, because an icon alone names nothing. */
function IconButton({
  label,
  disabled,
  onClick,
  children
}: {
  label: string
  disabled: boolean
  onClick: () => void
  children: React.ReactNode
}): React.JSX.Element {
  return (
    <button className="icon-btn" title={label} aria-label={label} disabled={disabled} onClick={onClick}>
      <svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
        {children}
      </svg>
    </button>
  )
}

function NavItem({
  active,
  onClick,
  children,
  draggable,
  onDragStart,
  onDragEnd,
  onContextMenu,
  className,
  title
}: {
  active: boolean
  onClick: () => void
  children: React.ReactNode
  draggable?: boolean
  onDragStart?: (event: React.DragEvent<HTMLButtonElement>) => void
  onDragEnd?: () => void
  onContextMenu?: (event: React.MouseEvent<HTMLButtonElement>) => void
  className?: string
  title?: string
}): React.JSX.Element {
  return (
    <button
      className={`nav-item${active ? ' nav-item--active' : ''}${className ? ` ${className}` : ''}`}
      title={title}
      onClick={onClick}
      onContextMenu={onContextMenu}
      draggable={draggable}
      onDragStart={onDragStart}
      onDragEnd={onDragEnd}
    >
      {children}
    </button>
  )
}

function DaemonNotice({
  status,
  remoteLabel
}: {
  status: ReturnType<typeof useDaemonStatus>
  remoteLabel: string | null
}): React.JSX.Element {
  // ⚠️ A remote is reached, never started: nothing this window does can launch a daemon over there.
  if (remoteLabel) {
    return (
      <div className="empty">
        <h2>{status.state === 'error' ? `Cannot reach ${remoteLabel}` : `Connecting to ${remoteLabel}…`}</h2>
        <p>
          This window is showing another computer&apos;s fleet, over Tailscale. Warmstart must be running
          there — in the tray is enough — with <strong>Allow paired desktops</strong> on. Switch back to
          This computer from the picker above Overview at any time.
        </p>
        {status.state === 'error' && (
          <>
            <div className="alert">{status.message}</div>
            <button className="btn btn--primary" onClick={() => void window.agentyard.startDaemon()}>
              Try again
            </button>
          </>
        )}
      </div>
    )
  }
  return (
    <div className="empty">
      <h2>{status.state === 'error' ? 'orchestratord did not start' : 'Starting orchestratord…'}</h2>
      <p>
        The fleet runs in a background daemon so that closing this window stops nothing. Quota
        windows are hours long; progress should not depend on a window being open.
      </p>
      {status.state === 'error' && (
        <>
          <div className="alert">{status.message}</div>
          <button className="btn btn--primary" onClick={() => void window.agentyard.startDaemon()}>
            Try again
          </button>
        </>
      )}
    </div>
  )
}

/**
 * A project route, resolved.
 *
 * ⚠️ The id in the route can outlive the project it names — another window can archive or remove one
 * while this one is looking at it. Saying so and offering the way back is the whole handling; a
 * blank pane would leave somebody wondering which of the two of them was broken.
 */
function ProjectRoute({
  route,
  setRoute,
  projects,
  archivedProjects,
  resources,
  refreshProjects,
  pendingDeliveries,
  fleet,
  keyboard,
  setKeyboard,
  openSession,
  setOpenSession,
  composeFrom
}: {
  route: { kind: 'project'; id: string; tab: ProjectTab; taskId?: string }
  setRoute: (route: Route) => void
  projects: Project[]
  archivedProjects: Project[]
  resources: ResourceAvailability[]
  refreshProjects: () => Promise<void>
  pendingDeliveries?: PullRequestDelivery[]
  fleet: ReturnType<typeof useFleet>['fleet']
  keyboard: boolean
  setKeyboard: (v: boolean) => void
  openSession: string | null
  setOpenSession: (id: string | null) => void
  composeFrom: (seed: ComposerSeed) => void
}): React.JSX.Element {
  // An archived project still opens, from the sidebar's Archived view, so its history and its
  // Unarchive are one click away (t901).
  const project = projects.find((p) => p.id === route.id) ?? archivedProjects.find((p) => p.id === route.id)

  if (!project) {
    return (
      <div className="empty-inline">
        <p>That project is no longer here.</p>
        <p className="dim">It may have been archived or removed since this pane was opened.</p>
        <button className="btn" onClick={() => setRoute({ kind: 'overview', page: 'dashboard' })}>
          Back to Overview
        </button>
      </div>
    )
  }

  return (
    <ProjectView
      project={project}
      tab={route.tab}
      // ⚠️ The open task survives a tab change. Somebody who steps out to Cost and back expects the
      // task they were reading to still be there, and re-picking it from the list is the cost of
      // forgetting it.
      setTab={(tab) => setRoute({ kind: 'project', id: route.id, tab, ...(route.taskId ? { taskId: route.taskId } : {}) })}
      taskId={route.taskId ?? null}
      openTask={(taskId) => setRoute({ kind: 'project', id: route.id, tab: 'thread', taskId })}
      projects={projects}
      resources={resources}
      refreshProjects={refreshProjects}
      pendingDeliveries={pendingDeliveries}
      fleet={fleet}
      keyboard={keyboard}
      setKeyboard={setKeyboard}
      openSession={openSession}
      setOpenSession={setOpenSession}
      composeFrom={composeFrom}
    />
  )
}

interface RouteErrorBoundaryProps {
  resetKey: string
  onRecover: () => void
  children: ReactNode
}

interface RouteErrorBoundaryState {
  error: Error | null
}

/** Ensures a render error inside one route never blanks the entire shell or bricks navigation. */
export class RouteErrorBoundary extends Component<RouteErrorBoundaryProps, RouteErrorBoundaryState> {
  override state: RouteErrorBoundaryState = { error: null }

  static getDerivedStateFromError(error: Error): RouteErrorBoundaryState {
    return { error }
  }

  override componentDidUpdate(prevProps: RouteErrorBoundaryProps): void {
    if (this.state.error && prevProps.resetKey !== this.props.resetKey) {
      this.setState({ error: null })
    }
  }

  override componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error('Route render failed:', error, info.componentStack)
  }

  override render(): ReactNode {
    if (this.state.error) {
      return (
        <div className="panel" role="alert">
          <header className="panel-head">
            <div>
              <h2>This view failed to render</h2>
              <p className="panel-sub">{this.state.error.message || 'Unexpected UI error.'}</p>
            </div>
          </header>
          <div className="form-actions">
            <button
              type="button"
              className="btn btn--primary"
              onClick={() => {
                this.setState({ error: null })
                this.props.onRecover()
              }}
            >
              Back to Overview
            </button>
          </div>
        </div>
      )
    }
    return this.props.children
  }
}
