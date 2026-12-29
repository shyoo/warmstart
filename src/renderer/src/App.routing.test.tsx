import { afterEach, describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

vi.mock('@xterm/xterm', () => ({ Terminal: vi.fn() }))
vi.mock('@xterm/addon-fit', () => ({ FitAddon: vi.fn() }))
vi.mock('./components/Terminal', () => ({
  TerminalPane: () => <div data-testid="terminal-pane-stub" />
}))
import { renderToStaticMarkup } from 'react-dom/server'
import type { Project, ResourceAvailability, Task } from '@shared/tasks'
import type { ModelOptions } from '@shared/protocol'
import { DEFAULT_UI_SETTINGS, type TargetsState } from '@shared/ipc'
import { RouteErrorBoundary } from './App'
import { Overview } from './components/Overview'
import { Controller } from './components/Controller'
import { Flow } from './components/Flow'
import { Scratchpad } from './components/Scratchpad'
import { Tasks } from './components/Tasks'
import { Conversations } from './components/Conversations'
import { Project as ProjectView } from './components/Project'
import { PROJECT_TABS } from './components/ProjectTabs'
import { RoutingModel, ROUTING_TABS } from './components/RoutingModel'
import { Statistics, STATISTICS_TABS } from './components/Statistics'
import { QualityReview } from './components/QualityReview'
import { Logs } from './components/Logs'
import { Workers } from './components/Workers'
import { AutoModelSettings } from './components/AutoModelSettings'
import { Doctor } from './components/Doctor'
import {
  ANALYTICS_TABS,
  AnalyticsPage,
  HISTORY_TABS,
  HistoryPage,
  SETTINGS_TABS,
  SettingsPage
} from './components/UtilityPages'
import { TargetContext, activeSummary } from './lib/target'
import { installTauriAgentyardBridge } from './lib/tauri-bridge'
import { modelLabel, syncOrchestratorPresetLabels } from './lib/modelname'
import type { FleetEntry } from './lib/daemon'

function makeProject(id: string, name: string): Project {
  return {
    id,
    name,
    root: `C:/Dev/${name}`,
    vcs: 'git',
    config: {
      schema_version: 1,
      name,
      landing: { finish: 'commit-and-merge', target: 'main' },
      workspaces: { poolSize: 3, mode: 'worktree' }
    },
    configPath: `C:/Dev/${name}/.warmstart/project.json`,
    createdAt: 1,
    archivedAt: null,
    rootExists: true
  }
}

function makeResources(projectId: string): ResourceAvailability[] {
  return [
    {
      resource: {
        id: `workspace:${projectId}`,
        projectId,
        kind: 'counted',
        label: 'Workspace pool',
        capacity: 3,
        members: ['ws1', 'ws2', 'ws3'],
        meta: {}
      },
      inUse: 1,
      free: 2,
      claims: [
        {
          id: 'claim-1',
          resourceId: `workspace:${projectId}`,
          member: 'ws1',
          holder: 'task-1',
          amount: 1,
          acquiredAt: 1000,
          releasedAt: null
        }
      ]
    }
  ]
}

function makeFleet(): FleetEntry[] {
  return [
    {
      worker: {
        id: 'w-agy',
        adapterId: 'antigravity-cli',
        label: 'Antigravity',
        isolationRoot: 'C:/iso/agy',
        createdAt: 1,
        enabled: true,
        humanOccupied: false,
        maxConcurrent: 1,
        identity: {
          loggedIn: true,
          availableModels: ['claude-opus-4-6-thinking', 'claude-sonnet-4-6'],
          discoveredModels: [{ id: 'gemini-4-neon', label: 'Gemini 4 Neon', effortLevels: [] }]
        },
        retiredAt: null,
        role: 'worker',
        health: null,
        defaultModel: 'claude-sonnet-4-6',
        defaultEffort: null,
        defaultModels: null,
        sortOrder: 0,
        gradingModel: null,
        gradingEnabled: false,
        credits: null,
        creditsIntent: null,
        gradingEffort: null,
        summarisingModel: null,
        unattendedAuthority: 'sandboxed-only',
        modelRoutes: null,
        judgmentModel: null,
        judgmentEffort: null,
        outage: null,
        pricingOverride: null,
        orchestratorPresets: [
          {
            id: 'orchestrator:carbon-high-orchestrator',
            label: 'Neon XHigh Orchestrator',
            plannerModel: 'claude-opus-4-6-thinking',
            plannerEffort: null,
            executorModel: 'claude-sonnet-4-6',
            executorEffort: null
          }
        ]
      },
      quota: null,
      sessions: []
    }
  ]
}

function stubTauriWindow(): { invoke: ReturnType<typeof vi.fn>; targetsState: TargetsState } {
  const invoke = vi.fn(async (command: string, args?: Record<string, unknown>) => {
    switch (command) {
      case 'plugin:event|listen':
        return 1
      case 'plugin:event|unlisten':
      case 'signal_quit_ready':
        return undefined
      case 'get_app_info':
        return { name: 'Warmstart', version: '0.3.18+84.gc61bbdcdd', platform: 'win32' }
      case 'get_ui_settings':
        return DEFAULT_UI_SETTINGS
      case 'get_zoom_factor':
        return 1
      case 'get_targets':
        return {
          active: 'local',
          targets: [{ id: 'local', label: 'This computer', kind: 'local', state: 'connected' }],
          canStoreCredentials: true
        }
      case 'rpc':
        if (args?.method === 'task.page') {
          return {
            tasks: [],
            total: 0,
            counts: { active: 0, needs_you: 0, blocked: 0, done: 0, failed: 0 }
          }
        }
        return []
      default:
        return null
    }
  })

  const win = {
    __TAURI_INTERNALS__: {
      invoke,
      transformCallback: () => 1,
      unregisterCallback: () => undefined
    },
    __TAURI_EVENT_PLUGIN_INTERNALS__: {
      unregisterListener: () => undefined
    }
  }
  vi.stubGlobal('window', win)
  installTauriAgentyardBridge()

  const targetsState: TargetsState = {
    active: 'local',
    targets: [
      {
        id: 'local',
        label: 'This computer',
        kind: 'local',
        url: null,
        state: 'connected',
        message: null,
        remoteAppVersion: null,
        rpcVersion: null,
        remoteNeedsUpgrade: false,
        pairedAt: null
      }
    ],
    canStoreCredentials: true
  }
  return { invoke, targetsState }
}

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('Tauri renderer routing and regressions', () => {
  it('installs Tauri bridge and resolves full dev version via window.agentyard.getAppInfo', async () => {
    const { invoke } = stubTauriWindow()
    const info = await (globalThis.window as unknown as { agentyard: { getAppInfo: () => Promise<{ version: string }> } }).agentyard.getAppInfo()
    expect(info.version).toBe('0.3.18+84.gc61bbdcdd')
    expect(invoke).toHaveBeenCalledWith('get_app_info', undefined)
  })

  it('RouteErrorBoundary catches synchronous route crashes and resets on navigation/recovery', () => {
    const err = new Error("Cannot read properties of undefined (reading 'filter')")
    const onRecover = vi.fn()
    const boundary = new RouteErrorBoundary({
      resetKey: 'project:p1:settings',
      onRecover,
      children: <div>ok</div>
    })

    // Initial error-free render renders children.
    expect(renderToStaticMarkup(boundary.render() as React.JSX.Element)).toContain('ok')

    // getDerivedStateFromError + render() produces the recoverable alert panel instead of a blank screen.
    boundary.state = RouteErrorBoundary.getDerivedStateFromError(err)
    const fallbackHtml = renderToStaticMarkup(boundary.render() as React.JSX.Element)
    expect(fallbackHtml).toContain('This view failed to render')
    expect(fallbackHtml).toContain('Back to Overview')
    expect(fallbackHtml).toContain('filter')

    const setStateSpy = vi.spyOn(boundary, 'setState').mockImplementation((updater) => {
      if (typeof updater === 'function') {
        Object.assign(boundary.state, updater(boundary.state, boundary.props))
      } else if (updater) {
        Object.assign(boundary.state, updater)
      }
    })

    // Clicking recovery clears error and navigates back to Overview.
    const alertEl = boundary.render() as React.JSX.Element
    const actionsDiv = (alertEl.props as { children: React.JSX.Element[] }).children[1]!
    const recoverBtn = (actionsDiv.props as { children: React.JSX.Element }).children
    ;(recoverBtn.props as { onClick: () => void }).onClick()
    expect(setStateSpy).toHaveBeenCalledWith({ error: null })
    expect(onRecover).toHaveBeenCalledTimes(1)

    // Navigating to a different route also clears any prior error automatically.
    boundary.state = RouteErrorBoundary.getDerivedStateFromError(new Error('route-boom'))
    setStateSpy.mockClear()
    boundary.componentDidUpdate({
      resetKey: 'project:p1:tasks',
      onRecover,
      children: null
    })
    expect(setStateSpy).toHaveBeenCalledWith({ error: null })
    expect(boundary.state.error).toBeNull()
  })

  it('renders every project tab under Tauri bridge including Settings with active claims', () => {
    const { targetsState } = stubTauriWindow()
    const ctx = { state: targetsState, active: activeSummary(targetsState) }
    const project = makeProject('p-warmstart', 'warmstart')
    const resources = makeResources(project.id)
    const fleet = makeFleet()

    for (const { id: tab } of PROJECT_TABS) {
      const html = renderToStaticMarkup(
        <TargetContext.Provider value={ctx}>
          <ProjectView
            project={project}
            tab={tab}
            setTab={() => undefined}
            taskId={null}
            openTask={() => undefined}
            projects={[project]}
            resources={resources}
            refreshProjects={async () => undefined}
            pendingDeliveries={[]}
            fleet={fleet}
            keyboard={false}
            setKeyboard={() => undefined}
            openSession={null}
            setOpenSession={() => undefined}
            composeFrom={() => undefined}
          />
        </TargetContext.Provider>
      )
      expect(html).toContain('warmstart')
      if (tab === 'settings') {
        expect(html).toContain('What this project contends for')
        expect(html).toContain('task-1')
        expect(html).toContain('2/3')
      }
      if (tab === 'tasks') {
        expect(html).toContain('Loading tasks…')
      }
    }
  })

  it('renders every non-project route view without crashing', () => {
    const { targetsState } = stubTauriWindow()
    const ctx = { state: targetsState, active: activeSummary(targetsState) }
    const project = makeProject('p-1', 'warmstart')
    const fleet = makeFleet()

    const views: React.JSX.Element[] = [
      <Overview key="overview" />,
      <Controller key="ctrl" now={10_000} />,
      <Flow key="flow" projectId={project.id} fleet={fleet} onOpenTask={() => undefined} />,
      <Scratchpad key="scratch" project={project} composeFrom={() => undefined} onOpenTask={() => undefined} />,
      <Tasks key="tasks" projects={[project]} projectId={project.id} fleet={fleet} onOpenTask={() => undefined} />,
      <Conversations key="conv" projectId={project.id} projectName={project.name} onOpenTask={() => undefined} />,
      <Logs key="logs" now={10_000} />,
      <Workers key="workers" fleet={fleet} refresh={async () => undefined} applyWorker={() => undefined} />,
      <AutoModelSettings key="auto" fleet={fleet} refresh={async () => undefined} />,
      <Doctor key="doctor" now={10_000} />,
      <QualityReview key="qr" projects={[project]} onOpenTask={() => undefined} onOpenStatistics={() => undefined} />,
      ...ROUTING_TABS.map((t) => (
        <RoutingModel key={`rm:${t.id}`} tab={t.id} setTab={() => undefined} now={10_000} onOpenQualityReview={() => undefined} />
      )),
      ...STATISTICS_TABS.map((t) => (
        <Statistics key={`st:${t.id}`} tab={t.id} setTab={() => undefined} onOpenQualityReview={() => undefined} />
      ))
    ]

    for (const view of views) {
      const html = renderToStaticMarkup(
        <TargetContext.Provider value={ctx}>{view}</TargetContext.Provider>
      )
      expect(html.length).toBeGreaterThan(0)
    }
  })

  it('keys project sub-views by project.id and guards Tasks.tsx task.page errors', () => {
    const projectSrc = readFileSync(resolve('src/renderer/src/components/Project.tsx'), 'utf8')
    expect(projectSrc).toContain('<Flow key={project.id}')
    expect(projectSrc).toContain('<Tasks\n          key={project.id}')
    expect(projectSrc).toContain('<Conversations key={project.id}')
    expect(projectSrc).toContain('<ProjectSessions\n          key={project.id}')
    expect(projectSrc).toContain('<ProjectSettings\n          key={project.id}')

    const tasksSrc = readFileSync(resolve('src/renderer/src/components/Tasks.tsx'), 'utf8')
    // Must catch rpc('task.page', ...) failures and clear loading state rather than spinning forever.
    expect(tasksSrc).toContain("catch (err)")
    expect(tasksSrc).toContain('setError(errorMessage(err))')
    expect(tasksSrc).toContain('setTasksLoaded(true)')
    // Must not reset restored page offset on StrictMode double-effect via boolean ref.
    expect(tasksSrc).toContain('prevFilterKey.current !== filterKey')
  })

  it('maps renamed orchestrator preset id to its label for picker display', () => {
    const fleet = makeFleet()
    syncOrchestratorPresetLabels(fleet.map((e) => e.worker))
    expect(modelLabel('orchestrator:carbon-high-orchestrator')).toBe('Neon XHigh Orchestrator')

    const opts: ModelOptions = {
      adapterId: 'antigravity-cli',
      costModelId: 'google.antigravity.2026-08',
      models: [
        {
          id: 'orchestrator:carbon-high-orchestrator',
          label: 'Neon XHigh Orchestrator',
          detail: 'Planner: claude-opus-4-6-thinking · Executor: claude-sonnet-4-6',
          contextWindow: 200_000,
          effortLevels: []
        }
      ],
      selectableEffort: false,
      customOrchestrator: true
    }
    const presetOpt = opts.models.find((m) => m.label === 'Neon XHigh Orchestrator')
    expect(presetOpt?.id).toBe('orchestrator:carbon-high-orchestrator')

    const dummyTask: Pick<Task, 'id' | 'projectId'> = { id: 't1', projectId: 'p1' }
    expect(dummyTask.projectId).toBe('p1')
  })

  it('shows full workspace path in WORKSPACE fact without duplicating directory fact after a work run', () => {
    const src = readFileSync(resolve('src/renderer/src/components/TaskThread.tsx'), 'utf8')
    expect(src).toContain('workspace ? (\n                    <span\n                      className="mono"\n                      title={`${workspace} (${workspaceChoice(task, detail.inheritedWorkspaceMode).displayLabel}')
    expect(src).toContain('{workspace && !(task.projectId && detail.runs.some((r) => r.kind === \'work\')) && (')
  })

  it('reconciles observed tasks into App sidebar and resyncs on reconnect (t1710)', () => {
    const appSrc = readFileSync(resolve('src/renderer/src/App.tsx'), 'utf8')
    expect(appSrc).toContain("const connectedKey = status.state === 'connected' ? `${status.pid}:${status.connectedAt}` : null")
    expect(appSrc).toContain('if (connectedKey) void refreshProjects()')
    expect(appSrc).toContain('subscribeObservedTasks(')
    expect(appSrc).toContain('projectCompletions.current.observe(fresh, true)')
    expect(appSrc).toContain('projectCompletions.current.observe([event.task], true)')
    expect(appSrc).toContain('noteTaskChangedEvent(event.task.id, target.id)')

    const tasksSrc = readFileSync(resolve('src/renderer/src/components/Tasks.tsx'), 'utf8')
    expect(tasksSrc).toContain('observeTasks(got.tasks, reqSeq, reqTarget)')

    const threadSrc = readFileSync(resolve('src/renderer/src/components/TaskThread.tsx'), 'utf8')
    expect(threadSrc).toContain('observeTasks([got.task], reqSeq, reqTarget)')

    const flowSrc = readFileSync(resolve('src/renderer/src/components/Flow.tsx'), 'utf8')
    expect(flowSrc).toContain('observeTasks(merged, reqSeq, reqTarget)')
  })

  it('renders unified SettingsPage tabs with Workers full width and global tabs constrained (t1724)', () => {
    const { targetsState } = stubTauriWindow()
    const ctx = { state: targetsState, active: activeSummary(targetsState) }
    const project = makeProject('p-1', 'warmstart')
    const resources = makeResources(project.id)
    const fleet = makeFleet()
    const counts = { running: 1, active: 2, total: 3 }

    for (const { id: tab } of SETTINGS_TABS) {
      const html = renderToStaticMarkup(
        <TargetContext.Provider value={ctx}>
          <SettingsPage
            tab={tab}
            setTab={() => undefined}
            fleet={fleet}
            counts={counts}
            refreshFleet={async () => undefined}
            applyWorker={() => undefined}
            projects={[project]}
            resources={resources}
            refreshProjects={async () => undefined}
            onAddProject={() => undefined}
            remoteMachineLabel={null}
          />
        </TargetContext.Provider>
      )
      expect(html).toContain('aria-label="Settings"')
      expect(html).toContain('1/2/3')
      if (tab === 'workers' || tab === 'auto-model') {
        expect(html).not.toContain('class="global-settings"')
      } else {
        expect(html).toContain('class="global-settings"')
      }
    }
  })

  it('renders unified AnalyticsPage and HistoryPage tab-in-tab views (t1724)', () => {
    const { targetsState } = stubTauriWindow()
    const ctx = { state: targetsState, active: activeSummary(targetsState) }
    const project = makeProject('p-1', 'warmstart')
    const fleet = makeFleet()

    for (const { id: page } of ANALYTICS_TABS) {
      const html = renderToStaticMarkup(
        <TargetContext.Provider value={ctx}>
          <AnalyticsPage
            page={page}
            statisticsTab="price"
            routingTab="overview"
            fleet={fleet}
            projects={[project]}
            qualityBatchRunning={true}
            onSelectPage={() => undefined}
            setStatisticsTab={() => undefined}
            setRoutingTab={() => undefined}
            onOpenQualityReview={() => undefined}
            onOpenQualityTask={() => undefined}
            onBackToQualityReview={() => undefined}
            onOpenQualityStatistics={() => undefined}
          />
        </TargetContext.Provider>
      )
      expect(html).toContain('aria-label="Analytics"')
      expect(html).toContain('class="working"')
      if (page === 'statistics') {
        expect(html).toContain('Model Price per Task')
        expect(html).toContain('Velocity per Task')
        expect(html).toContain('Quality per Task')
      }
      if (page === 'routing-model') {
        expect(html).toContain('aria-label="Contents"')
        expect(html).toContain('Routing Model v')
      }
      if (page === 'quality-review') {
        expect(html).toContain('Quality Review')
      }
    }

    for (const { id: page } of HISTORY_TABS) {
      const html = renderToStaticMarkup(
        <TargetContext.Provider value={ctx}>
          <HistoryPage
            page={page}
            fleet={fleet}
            onSelectPage={() => undefined}
            onOpenConversationTask={() => undefined}
            onBackToConversations={() => undefined}
          />
        </TargetContext.Provider>
      )
      expect(html).toContain('aria-label="History"')
      expect(html).toContain('Conversations')
      expect(html).toContain('Logs')
    }
  })
})
