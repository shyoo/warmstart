import { useCallback, useEffect, useState } from 'react'
import { errorMessage } from '@shared/errors.js'
import type {
  MissedPolicy,
  OverlapPolicy,
  RecurrenceSchedule,
  RecurringTask
} from '@shared/recurrence'
import { WEEKDAY_LABELS } from '@shared/recurrence'
import type { FinishPolicyChoice, WorkspaceModeChoice } from '@shared/tasks'
import { FINISH_LABELS, FINISH_ORDER, WORKSPACE_MODE_LABELS } from '@shared/tasks'
import { rpc, useDaemonEvents } from '../lib/daemon'
import { whenParts } from '../lib/format'

type ScheduleKind = RecurrenceSchedule['kind']

interface DraftState {
  title: string
  prompt: string
  kind: ScheduleKind
  time: string
  days: number[]
  dayOfMonth: number
  intervalAmount: number
  intervalUnit: 'm' | 'h' | 'd' | 'w'
  cron: string
  timezone: string
  priority: 'P0' | 'P1' | 'P2' | 'P3'
  finishPolicy: FinishPolicyChoice
  workspaceMode: WorkspaceModeChoice
  overlapPolicy: OverlapPolicy
  missedPolicy: MissedPolicy
  maxRuns: string
}

const DEFAULT_DRAFT: DraftState = {
  title: '',
  prompt: '',
  kind: 'daily',
  time: '09:00',
  days: [1, 2, 3, 4, 5],
  dayOfMonth: 1,
  intervalAmount: 2,
  intervalUnit: 'h',
  cron: '0 9 * * 1-5',
  timezone: 'local',
  priority: 'P2',
  finishPolicy: 'inherit',
  workspaceMode: 'inherit',
  overlapPolicy: 'allow',
  missedPolicy: 'run_once',
  maxRuns: ''
}

function splitMinutes(everyMinutes: number): { amount: number; unit: 'm' | 'h' | 'd' | 'w' } {
  if (everyMinutes % (7 * 24 * 60) === 0) return { amount: everyMinutes / (7 * 24 * 60), unit: 'w' }
  if (everyMinutes % (24 * 60) === 0) return { amount: everyMinutes / (24 * 60), unit: 'd' }
  if (everyMinutes % 60 === 0) return { amount: everyMinutes / 60, unit: 'h' }
  return { amount: everyMinutes, unit: 'm' }
}

function draftFromRecurring(rec: RecurringTask): DraftState {
  const base: DraftState = {
    ...DEFAULT_DRAFT,
    title: rec.title,
    prompt: rec.prompt === rec.title ? '' : rec.prompt,
    timezone: rec.timezone || 'local',
    priority: rec.priority,
    finishPolicy: rec.finishPolicy,
    workspaceMode: rec.workspaceMode,
    overlapPolicy: rec.overlapPolicy,
    missedPolicy: rec.missedPolicy,
    maxRuns: rec.maxRuns ? String(rec.maxRuns) : ''
  }
  const s = rec.schedule
  if (s.kind === 'daily') return { ...base, kind: 'daily', time: s.time }
  if (s.kind === 'weekly') return { ...base, kind: 'weekly', days: s.days, time: s.time }
  if (s.kind === 'monthly') return { ...base, kind: 'monthly', dayOfMonth: s.dayOfMonth, time: s.time }
  if (s.kind === 'interval') {
    const { amount, unit } = splitMinutes(s.everyMinutes)
    return { ...base, kind: 'interval', intervalAmount: amount, intervalUnit: unit }
  }
  return { ...base, kind: 'cron', cron: s.expression }
}

function scheduleFromDraft(draft: DraftState): RecurrenceSchedule {
  switch (draft.kind) {
    case 'daily':
      return { kind: 'daily', time: draft.time }
    case 'weekly':
      return { kind: 'weekly', days: draft.days, time: draft.time }
    case 'monthly':
      return { kind: 'monthly', dayOfMonth: draft.dayOfMonth, time: draft.time }
    case 'interval': {
      const mult =
        draft.intervalUnit === 'w' ? 7 * 24 * 60 :
        draft.intervalUnit === 'd' ? 24 * 60 :
        draft.intervalUnit === 'h' ? 60 : 1
      return { kind: 'interval', everyMinutes: Math.max(1, Math.round(draft.intervalAmount * mult)) }
    }
    case 'cron':
      return { kind: 'cron', expression: draft.cron.trim() }
  }
}

function formatTs(ts: number | null): string {
  if (ts === null) return '—'
  const parts = whenParts(ts)
  return `${parts.date} ${parts.time}`.trim()
}

export function RecurringTasksPanel({
  projectId,
  onOpenTask,
  onClose
}: {
  projectId: string | null
  onOpenTask: (taskId: string) => void
  onClose: () => void
}): React.JSX.Element {
  const [items, setItems] = useState<RecurringTask[]>([])
  const [loading, setLoading] = useState(true)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [editingId, setEditingId] = useState<string | null>(null)
  const [showForm, setShowForm] = useState(false)
  const [draft, setDraft] = useState<DraftState>(DEFAULT_DRAFT)
  const [saving, setSaving] = useState(false)
  const [pendingDelete, setPendingDelete] = useState<RecurringTask | null>(null)

  const load = useCallback(async () => {
    try {
      const res = await rpc('recurring.list', {
        ...(projectId ? { projectId } : {}),
        includeDisabled: true
      })
      setItems(res.items)
      setError(null)
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setLoading(false)
    }
  }, [projectId])

  useEffect(() => {
    void load()
  }, [load])

  useDaemonEvents(
    useCallback(
      (ev) => {
        if (ev.type === 'recurring.changed') {
          void load()
        }
      },
      [load]
    )
  )

  const startCreate = (): void => {
    setEditingId(null)
    setDraft(DEFAULT_DRAFT)
    setShowForm(true)
    setError(null)
  }

  const startEdit = (rec: RecurringTask): void => {
    setEditingId(rec.id)
    setDraft(draftFromRecurring(rec))
    setShowForm(true)
    setError(null)
  }

  const toggleDay = (day: number): void => {
    setDraft((prev) => {
      const has = prev.days.includes(day)
      const next = has ? prev.days.filter((d) => d !== day) : [...prev.days, day].sort((a, b) => a - b)
      return { ...prev, days: next.length > 0 ? next : prev.days }
    })
  }

  const handleSave = async (e: React.FormEvent): Promise<void> => {
    e.preventDefault()
    if (!draft.title.trim()) {
      setError('Title is required.')
      return
    }
    const maxRunsNum = draft.maxRuns.trim() ? Number.parseInt(draft.maxRuns.trim(), 10) : null
    if (maxRunsNum !== null && (!Number.isFinite(maxRunsNum) || maxRunsNum < 1)) {
      setError('Max runs must be a positive integer.')
      return
    }
    setSaving(true)
    setError(null)
    try {
      const schedule = scheduleFromDraft(draft)
      const payload = {
        title: draft.title.trim(),
        prompt: draft.prompt.trim() || draft.title.trim(),
        schedule,
        timezone: draft.timezone.trim() || 'local',
        priority: draft.priority,
        finishPolicy: draft.finishPolicy,
        workspaceMode: draft.workspaceMode,
        overlapPolicy: draft.overlapPolicy,
        missedPolicy: draft.missedPolicy,
        maxRuns: maxRunsNum
      }
      if (editingId) {
        await rpc('recurring.update', { id: editingId, ...payload })
      } else {
        await rpc('recurring.create', {
          ...payload,
          ...(projectId ? { projectId } : {})
        })
      }
      setShowForm(false)
      setEditingId(null)
      setDraft(DEFAULT_DRAFT)
      await load()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setSaving(false)
    }
  }

  const actOn = async (id: string, fn: () => Promise<unknown>): Promise<void> => {
    setBusyId(id)
    setError(null)
    try {
      await fn()
      await load()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusyId(null)
    }
  }

  return (
    <section className="recurring-panel" aria-label="Recurring tasks">
      <div className="recurring-panel-head">
        <div>
          <h3>Recurring tasks</h3>
          <p className="dim">
            Zero-token schedules that automatically file a new task on each due run (daily, weekly, monthly, interval, or cron).
          </p>
        </div>
        <div className="recurring-panel-actions">
          {!showForm && (
            <button type="button" className="btn btn--sm btn--primary" onClick={startCreate}>
              New schedule
            </button>
          )}
          <button type="button" className="btn btn--sm" onClick={onClose}>
            Hide
          </button>
        </div>
      </div>

      {error && <div className="alert">{error}</div>}

      {pendingDelete && (
        <div className="confirm-shade" role="presentation">
          <div className="confirm-dialog" role="alertdialog" aria-modal="true">
            <h3>Delete r{pendingDelete.seq}?</h3>
            <p>
              Remove recurring schedule &ldquo;{pendingDelete.title}&rdquo;? Previously spawned tasks will be kept.
            </p>
            <div className="confirm-actions">
              <button type="button" className="btn" onClick={() => setPendingDelete(null)}>
                No
              </button>
              <button
                type="button"
                className="btn btn--danger"
                onClick={() => {
                  const target = pendingDelete
                  setPendingDelete(null)
                  void actOn(target.id, () => rpc('recurring.delete', { id: target.id }))
                }}
              >
                Yes, delete
              </button>
            </div>
          </div>
        </div>
      )}

      {showForm && (
        <form className="recurring-form" onSubmit={(e) => void handleSave(e)}>
          <div className="recurring-form-row">
            <label className="recurring-field recurring-field--grow">
              <span>Title</span>
              <input
                type="text"
                value={draft.title}
                onChange={(e) => setDraft((d) => ({ ...d, title: e.target.value }))}
                placeholder="e.g. Daily lint and dependency audit"
                required
              />
            </label>
            <label className="recurring-field">
              <span>Priority</span>
              <select
                value={draft.priority}
                onChange={(e) =>
                  setDraft((d) => ({ ...d, priority: e.target.value as DraftState['priority'] }))
                }
              >
                <option value="P0">P0</option>
                <option value="P1">P1</option>
                <option value="P2">P2</option>
                <option value="P3">P3</option>
              </select>
            </label>
          </div>

          <label className="recurring-field">
            <span>Prompt</span>
            <textarea
              rows={2}
              value={draft.prompt}
              onChange={(e) => setDraft((d) => ({ ...d, prompt: e.target.value }))}
              placeholder="Optional detailed prompt (defaults to title)"
            />
          </label>

          <div className="recurring-form-row">
            <label className="recurring-field">
              <span>Repeat</span>
              <select
                value={draft.kind}
                onChange={(e) => setDraft((d) => ({ ...d, kind: e.target.value as ScheduleKind }))}
              >
                <option value="daily">Daily</option>
                <option value="weekly">Weekly</option>
                <option value="monthly">Monthly</option>
                <option value="interval">Every interval</option>
                <option value="cron">Cron (5-field)</option>
              </select>
            </label>

            {(draft.kind === 'daily' || draft.kind === 'weekly' || draft.kind === 'monthly') && (
              <label className="recurring-field">
                <span>Time</span>
                <input
                  type="time"
                  value={draft.time}
                  onChange={(e) => setDraft((d) => ({ ...d, time: e.target.value }))}
                />
              </label>
            )}

            {draft.kind === 'monthly' && (
              <label className="recurring-field">
                <span>Day of month</span>
                <input
                  type="number"
                  min={1}
                  max={31}
                  value={draft.dayOfMonth}
                  onChange={(e) =>
                    setDraft((d) => ({
                      ...d,
                      dayOfMonth: Math.min(31, Math.max(1, Number(e.target.value) || 1))
                    }))
                  }
                />
              </label>
            )}

            {draft.kind === 'interval' && (
              <>
                <label className="recurring-field">
                  <span>Every</span>
                  <input
                    type="number"
                    min={1}
                    value={draft.intervalAmount}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        intervalAmount: Math.max(1, Number(e.target.value) || 1)
                      }))
                    }
                  />
                </label>
                <label className="recurring-field">
                  <span>Unit</span>
                  <select
                    value={draft.intervalUnit}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        intervalUnit: e.target.value as DraftState['intervalUnit']
                      }))
                    }
                  >
                    <option value="m">Minutes</option>
                    <option value="h">Hours</option>
                    <option value="d">Days</option>
                    <option value="w">Weeks</option>
                  </select>
                </label>
              </>
            )}

            {draft.kind === 'cron' && (
              <label className="recurring-field recurring-field--grow">
                <span>Expression</span>
                <input
                  type="text"
                  className="mono"
                  value={draft.cron}
                  onChange={(e) => setDraft((d) => ({ ...d, cron: e.target.value }))}
                  placeholder="0 9 * * 1-5"
                />
              </label>
            )}

            {draft.kind !== 'interval' && (
              <label className="recurring-field">
                <span>Timezone</span>
                <input
                  type="text"
                  value={draft.timezone}
                  onChange={(e) => setDraft((d) => ({ ...d, timezone: e.target.value }))}
                  placeholder="local / UTC / -08:00"
                />
              </label>
            )}
          </div>

          {draft.kind === 'weekly' && (
            <div className="recurring-days" role="group" aria-label="Days of week">
              {WEEKDAY_LABELS.map((day) => {
                const active = draft.days.includes(day.value)
                return (
                  <button
                    key={day.value}
                    type="button"
                    className={`btn btn--sm${active ? ' btn--primary' : ''}`}
                    aria-pressed={active}
                    onClick={() => toggleDay(day.value)}
                  >
                    {day.short}
                  </button>
                )
              })}
            </div>
          )}

          <div className="recurring-form-row">
            <label className="recurring-field">
              <span>Finish policy</span>
              <select
                value={draft.finishPolicy}
                onChange={(e) =>
                  setDraft((d) => ({ ...d, finishPolicy: e.target.value as FinishPolicyChoice }))
                }
              >
                <option value="inherit">Inherit</option>
                {FINISH_ORDER.map((fp) => (
                  <option key={fp} value={fp}>
                    {FINISH_LABELS[fp]}
                  </option>
                ))}
              </select>
            </label>
            <label className="recurring-field">
              <span>Workspace</span>
              <select
                value={draft.workspaceMode}
                onChange={(e) =>
                  setDraft((d) => ({ ...d, workspaceMode: e.target.value as WorkspaceModeChoice }))
                }
              >
                <option value="inherit">Inherit</option>
                <option value="worktree">{WORKSPACE_MODE_LABELS.worktree}</option>
                <option value="trunk">{WORKSPACE_MODE_LABELS.trunk}</option>
              </select>
            </label>
            <label className="recurring-field">
              <span>If still running</span>
              <select
                value={draft.overlapPolicy}
                onChange={(e) =>
                  setDraft((d) => ({ ...d, overlapPolicy: e.target.value as OverlapPolicy }))
                }
              >
                <option value="allow">Run anyway</option>
                <option value="skip_if_active">Skip while active</option>
              </select>
            </label>
            <label className="recurring-field">
              <span>If missed</span>
              <select
                value={draft.missedPolicy}
                onChange={(e) =>
                  setDraft((d) => ({ ...d, missedPolicy: e.target.value as MissedPolicy }))
                }
              >
                <option value="run_once">Run once</option>
                <option value="skip">Skip overdue</option>
              </select>
            </label>
            <label className="recurring-field">
              <span>Max runs</span>
              <input
                type="number"
                min={1}
                value={draft.maxRuns}
                onChange={(e) => setDraft((d) => ({ ...d, maxRuns: e.target.value }))}
                placeholder="∞"
              />
            </label>
          </div>

          <div className="recurring-form-actions">
            <button type="submit" className="btn btn--primary" disabled={saving}>
              {saving ? 'Saving…' : editingId ? 'Save changes' : 'Create schedule'}
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => {
                setShowForm(false)
                setEditingId(null)
              }}
            >
              Cancel
            </button>
          </div>
        </form>
      )}

      {loading ? (
        <div className="dim">Loading recurring schedules…</div>
      ) : items.length === 0 ? (
        <div className="empty-inline">
          <p className="dim">No recurring schedules yet.</p>
        </div>
      ) : (
        <div className="recurring-list">
          {items.map((rec) => {
            const busy = busyId === rec.id
            return (
              <div key={rec.id} className={`recurring-row${rec.enabled ? '' : ' recurring-row--paused'}`}>
                <div className="recurring-row-main">
                  <div className="recurring-row-title">
                    <span className="mono dim">r{rec.seq}</span>
                    <strong>{rec.title}</strong>
                    <span className="tag">{rec.enabled ? 'active' : 'paused'}</span>
                    <span className="dim">{rec.scheduleLabel}</span>
                  </div>
                  <div className="recurring-row-meta dim">
                    <span>Next: {formatTs(rec.nextRunAt)}</span>
                    <span>Runs: {rec.runCount}{rec.maxRuns ? ` / ${rec.maxRuns}` : ''}</span>
                    {rec.lastTaskId && rec.lastTaskSeq !== null && (
                      <button
                        type="button"
                        className="link-btn mono"
                        onClick={() => onOpenTask(rec.lastTaskId!)}
                      >
                        Last: t{rec.lastTaskSeq}
                      </button>
                    )}
                    {rec.lastNote && <span>{rec.lastNote}</span>}
                  </div>
                </div>
                <div className="recurring-row-actions">
                  <button
                    type="button"
                    className="btn btn--sm"
                    disabled={busy}
                    onClick={() => void actOn(rec.id, () => rpc('recurring.runNow', { id: rec.id }))}
                  >
                    Run now
                  </button>
                  <button
                    type="button"
                    className="btn btn--sm"
                    disabled={busy}
                    onClick={() =>
                      void actOn(rec.id, () =>
                        rpc(rec.enabled ? 'recurring.pause' : 'recurring.resume', { id: rec.id })
                      )
                    }
                  >
                    {rec.enabled ? 'Pause' : 'Resume'}
                  </button>
                  <button type="button" className="btn btn--sm" disabled={busy} onClick={() => startEdit(rec)}>
                    Edit
                  </button>
                  <button
                    type="button"
                    className="btn btn--sm btn--danger"
                    disabled={busy}
                    onClick={() => setPendingDelete(rec)}
                  >
                    Delete
                  </button>
                </div>
              </div>
            )
          })}
        </div>
      )}
    </section>
  )
}
