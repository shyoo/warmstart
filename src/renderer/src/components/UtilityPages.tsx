import type { Worker } from '@shared/protocol'
import type { Project, ResourceAvailability } from '@shared/tasks'
import { useNow, type FleetEntry } from '../lib/daemon'
import { Working } from '../lib/taskview'
import { AppSettings } from './AppSettings'
import { AutoModelSettings } from './AutoModelSettings'
import { Conversations } from './Conversations'
import { Doctor } from './Doctor'
import { FleetSettings } from './FleetSettings'
import { Logs } from './Logs'
import { Projects } from './Projects'
import { QualityReview } from './QualityReview'
import { RemoteAccess } from './RemoteAccess'
import { RemoteMachines } from './RemoteMachines'
import { RoutingModel, type RoutingTab } from './RoutingModel'
import type { WorkerCounts } from './SidebarFooter'
import { Statistics, type StatisticsTab } from './Statistics'
import { TaskThread } from './TaskThread'
import { Workers } from './Workers'

export type SettingsTab =
  | 'workers'
  | 'auto-model'
  | 'fleet'
  | 'behavior'
  | 'remote'
  | 'notice'
  | 'status'

export const SETTINGS_TABS: ReadonlyArray<{ id: SettingsTab; label: string }> = [
  { id: 'workers', label: 'Workers' },
  { id: 'auto-model', label: 'Auto model' },
  { id: 'fleet', label: 'Fleet settings' },
  { id: 'behavior', label: 'App behavior' },
  { id: 'remote', label: 'Remote connection' },
  { id: 'notice', label: 'Notice' },
  { id: 'status', label: 'Status' }
]

export type AnalyticsPageTab = 'statistics' | 'routing-model' | 'quality-review'

export const ANALYTICS_TABS: ReadonlyArray<{ id: AnalyticsPageTab; label: string }> = [
  { id: 'statistics', label: 'Statistics' },
  { id: 'routing-model', label: 'Routing Model' },
  { id: 'quality-review', label: 'Quality Review' }
]

export type HistoryPageTab = 'conversations' | 'logs'

export const HISTORY_TABS: ReadonlyArray<{ id: HistoryPageTab; label: string }> = [
  { id: 'conversations', label: 'Conversations' },
  { id: 'logs', label: 'Logs' }
]

function ClockedDoctor({ view }: { view: 'notice' | 'status' }): React.JSX.Element {
  const now = useNow()
  return <Doctor now={now} view={view} />
}

function ClockedRoutingModel(
  props: Omit<React.ComponentProps<typeof RoutingModel>, 'now'>
): React.JSX.Element {
  const now = useNow()
  return <RoutingModel {...props} now={now} />
}

function ClockedLogs(): React.JSX.Element {
  const now = useNow()
  return <Logs now={now} />
}

export function SettingsPage({
  tab,
  setTab,
  fleet,
  counts,
  refreshFleet,
  applyWorker,
  projects,
  resources,
  refreshProjects,
  onAddProject,
  remoteMachineLabel
}: {
  tab: SettingsTab
  setTab: (tab: SettingsTab) => void
  fleet: FleetEntry[]
  counts: WorkerCounts
  refreshFleet: () => Promise<void>
  applyWorker: (worker: Worker) => void
  projects: Project[]
  resources: ResourceAvailability[]
  refreshProjects: () => Promise<void>
  onAddProject: () => void
  remoteMachineLabel: string | null
}): React.JSX.Element {
  return (
    <section className="utility-page settings-page">
      <header className="page-head">
        <div>
          <h1>Settings</h1>
          <p>Workers, Auto model tiers, fleet-wide controls, app behavior, and remote access.</p>
        </div>
      </header>
      <nav className="tabs utility-page-tabs settings-page-tabs" aria-label="Settings">
        {SETTINGS_TABS.map((item) => (
          <button
            key={item.id}
            type="button"
            className={`tab${tab === item.id ? ' tab--active' : ''}`}
            aria-current={tab === item.id ? 'page' : undefined}
            onClick={() => setTab(item.id)}
          >
            <span>{item.label}</span>
            {item.id === 'workers' && (
              <span
                className="utility-tab-count num"
                title={`${counts.running} running · ${counts.active} active · ${counts.total} total worker${counts.total === 1 ? '' : 's'}`}
              >
                {counts.running}/{counts.active}/{counts.total}
              </span>
            )}
          </button>
        ))}
      </nav>
      {tab === 'workers' && (
        <Workers fleet={fleet} refresh={refreshFleet} applyWorker={applyWorker} />
      )}
      {tab === 'auto-model' && <AutoModelSettings fleet={fleet} refresh={refreshFleet} />}
      {tab === 'fleet' && (
        <div className="global-settings">
          <div className="panel">
            <header className="panel-head">
              <div>
                <h2>Fleet settings</h2>
                <p className="panel-sub">Defaults every project and session inherits.</p>
              </div>
            </header>
            <FleetSettings />
          </div>
        </div>
      )}
      {tab === 'behavior' && (
        <div className="global-settings">
          <AppSettings />
        </div>
      )}
      {tab === 'remote' && (
        <div className="global-settings">
          <RemoteAccess machineLabel={remoteMachineLabel} />
          <RemoteMachines />
        </div>
      )}
      {tab === 'notice' && (
        <div className="global-settings">
          <ClockedDoctor view="notice" />
        </div>
      )}
      {tab === 'status' && (
        <div className="global-settings">
          <ClockedDoctor view="status" />
          <Projects
            projects={projects}
            resources={resources}
            refresh={refreshProjects}
            onAdd={onAddProject}
          />
        </div>
      )}
    </section>
  )
}

export function AnalyticsPage({
  page,
  statisticsTab,
  routingTab,
  taskId,
  fleet,
  projects,
  qualityBatchRunning,
  onSelectPage,
  setStatisticsTab,
  setRoutingTab,
  onOpenQualityReview,
  onOpenQualityTask,
  onBackToQualityReview,
  onOpenQualityStatistics
}: {
  page: AnalyticsPageTab
  statisticsTab: StatisticsTab
  routingTab: RoutingTab
  taskId?: string
  fleet: FleetEntry[]
  projects: Project[]
  qualityBatchRunning: boolean
  onSelectPage: (page: AnalyticsPageTab) => void
  setStatisticsTab: (tab: StatisticsTab) => void
  setRoutingTab: (tab: RoutingTab) => void
  onOpenQualityReview: () => void
  onOpenQualityTask: (taskId: string) => void
  onBackToQualityReview: () => void
  onOpenQualityStatistics: () => void
}): React.JSX.Element {
  return (
    <section className="utility-page analytics-page">
      <header className="page-head">
        <div>
          <h1>Analytics</h1>
          <p>Measured cost, velocity and quality, the routing model, and peer review coverage.</p>
        </div>
      </header>
      <nav className="tabs utility-page-tabs" aria-label="Analytics">
        {ANALYTICS_TABS.map((item) => (
          <button
            key={item.id}
            type="button"
            className={`tab${page === item.id ? ' tab--active' : ''}`}
            aria-current={page === item.id ? 'page' : undefined}
            onClick={() => onSelectPage(item.id)}
          >
            <span>{item.label}</span>
            {item.id === 'quality-review' && qualityBatchRunning && <Working />}
          </button>
        ))}
      </nav>
      {page === 'statistics' ? (
        <Statistics
          tab={statisticsTab}
          setTab={setStatisticsTab}
          onOpenQualityReview={onOpenQualityReview}
        />
      ) : page === 'routing-model' ? (
        <ClockedRoutingModel
          tab={routingTab}
          setTab={setRoutingTab}
          onOpenQualityReview={onOpenQualityReview}
        />
      ) : taskId ? (
        <TaskThread
          taskId={taskId}
          fleet={fleet}
          onBack={onBackToQualityReview}
          backLabel="Quality Review"
          onOpenTask={onOpenQualityTask}
        />
      ) : (
        <QualityReview
          projects={projects}
          onOpenTask={onOpenQualityTask}
          onOpenStatistics={onOpenQualityStatistics}
        />
      )}
    </section>
  )
}

export function HistoryPage({
  page,
  taskId,
  fleet,
  onSelectPage,
  onOpenConversationTask,
  onBackToConversations
}: {
  page: HistoryPageTab
  taskId?: string
  fleet: FleetEntry[]
  onSelectPage: (page: HistoryPageTab) => void
  onOpenConversationTask: (taskId: string) => void
  onBackToConversations: () => void
}): React.JSX.Element {
  return (
    <section className="utility-page history-page">
      <header className="page-head">
        <div>
          <h1>History</h1>
          <p>Fleet-wide agent conversations and live daemon logs.</p>
        </div>
      </header>
      <nav className="tabs utility-page-tabs" aria-label="History">
        {HISTORY_TABS.map((item) => (
          <button
            key={item.id}
            type="button"
            className={`tab${page === item.id ? ' tab--active' : ''}`}
            aria-current={page === item.id ? 'page' : undefined}
            onClick={() => onSelectPage(item.id)}
          >
            <span>{item.label}</span>
          </button>
        ))}
      </nav>
      {page === 'conversations' ? (
        taskId ? (
          <TaskThread
            taskId={taskId}
            fleet={fleet}
            onBack={onBackToConversations}
            backLabel="Conversations"
            onOpenTask={onOpenConversationTask}
          />
        ) : (
          <Conversations onOpenTask={onOpenConversationTask} />
        )
      ) : (
        <ClockedLogs />
      )}
    </section>
  )
}
