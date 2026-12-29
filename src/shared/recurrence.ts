import type { FinishPolicyChoice, TaskKind, WorkspaceModeChoice } from './tasks'

export type OverlapPolicy = 'allow' | 'skip_if_active'
export type MissedPolicy = 'run_once' | 'skip'

export type RecurrenceSchedule =
  | { kind: 'daily'; time: string }
  | { kind: 'weekly'; days: number[]; time: string }
  | { kind: 'monthly'; dayOfMonth: number; time: string }
  | { kind: 'interval'; everyMinutes: number }
  | { kind: 'cron'; expression: string }

export type RecurrenceScheduleInput = RecurrenceSchedule | string

export interface RecurringTask {
  id: string
  seq: number
  title: string
  prompt: string
  projectId: string | null
  kind: TaskKind
  priority: 'P0' | 'P1' | 'P2' | 'P3'
  finishPolicy: FinishPolicyChoice
  workspaceMode: WorkspaceModeChoice
  constraints: Record<string, unknown>
  mandate: Record<string, unknown>
  budget: Record<string, unknown>
  schedule: RecurrenceSchedule
  scheduleLabel: string
  timezone: string
  enabled: boolean
  overlapPolicy: OverlapPolicy
  missedPolicy: MissedPolicy
  nextRunAt: number | null
  lastRunAt: number | null
  lastTaskId: string | null
  lastTaskSeq: number | null
  lastStatus: string | null
  lastNote: string | null
  runCount: number
  maxRuns: number | null
  createdBy: Record<string, unknown>
  createdAt: number
  updatedAt: number
  deletedAt: number | null
}

export interface RecurringCreateParams {
  title: string
  prompt?: string
  projectId?: string | null
  schedule: RecurrenceScheduleInput
  timezone?: string
  kind?: TaskKind
  priority?: 'P0' | 'P1' | 'P2' | 'P3'
  finishPolicy?: FinishPolicyChoice
  workspaceMode?: WorkspaceModeChoice
  overlapPolicy?: OverlapPolicy
  missedPolicy?: MissedPolicy
  enabled?: boolean
  maxRuns?: number | null
}

export interface RecurringUpdateParams {
  id: string
  title?: string
  prompt?: string
  projectId?: string | null
  schedule?: RecurrenceScheduleInput
  timezone?: string
  kind?: TaskKind
  priority?: 'P0' | 'P1' | 'P2' | 'P3'
  finishPolicy?: FinishPolicyChoice
  workspaceMode?: WorkspaceModeChoice
  overlapPolicy?: OverlapPolicy
  missedPolicy?: MissedPolicy
  enabled?: boolean
  maxRuns?: number | null
}

export const WEEKDAY_LABELS: ReadonlyArray<{ value: number; short: string; label: string }> = [
  { value: 0, short: 'Sun', label: 'Sunday' },
  { value: 1, short: 'Mon', label: 'Monday' },
  { value: 2, short: 'Tue', label: 'Tuesday' },
  { value: 3, short: 'Wed', label: 'Wednesday' },
  { value: 4, short: 'Thu', label: 'Thursday' },
  { value: 5, short: 'Fri', label: 'Friday' },
  { value: 6, short: 'Sat', label: 'Saturday' }
]
