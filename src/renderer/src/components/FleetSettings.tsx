import { useCallback, useEffect, useState } from 'react'
import type {
  EpochBriefMode,
  FinishPolicy,
  FleetEpochRolloutMode,
  Objective,
  ObjectivePreset,
  SessionSharing
} from '@shared/tasks'
import {
  DEFAULT_FLEET_FINISH,
  DEFAULT_FLEET_SHARING,
  DEFAULT_OBJECTIVE,
  EPOCH_BRIEF_MODE_LABELS,
  FINISH_LABELS,
  FINISH_ORDER,
  FLEET_EPOCH_MODE_LABELS,
  OBJECTIVE_PRESET_LABELS,
  OBJECTIVE_PRESET_ORDER,
  PRESETS,
  presetOf
} from '@shared/tasks'
import { normalise } from '@shared/policy'
import type { DirectoryAccessMode, Settings } from '@shared/protocol'
import { rpc } from '../lib/daemon'
import { SettingRow, SettingSwitch } from './SettingRow'
import { SettingButtonSelect } from './SettingButtonSelect'
import { errorMessage } from '@shared/errors.js'

/**
 * Fleet-wide settings: what the scheduler optimizes for, how it intervenes, how often it probes.
 *
 * ⛔ These govern the *fleet*, unlike AppSettings which governs this window.
 *
 * ⚠️ One flat list of `SettingRow`s, deliberately. It carried six sub-headings that each restated
 * the one setting beneath them ("Automatic compaction" under a heading reading "Automatic
 * compaction") and a paragraph of reasoning per row, which is a page nobody reads twice. Each row
 * now says what the current state *does*; the reasoning lives in `docs/` and in the comments here,
 * where it is not re-read on every glance.
 */
export function FleetSettings(): React.JSX.Element {
  const [settings, setSettings] = useState<Settings | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const load = useCallback(async () => {
    try {
      setSettings(await rpc('settings.get'))
      setError(null)
    } catch (err) {
      setError(errorMessage(err))
    }
  }, [])

  useEffect(() => {
    void load()
  }, [load])

  /** ⛔ The row always paints what the daemon returned, never the value that was clicked. */
  const save = useCallback(async (patch: Partial<Settings>) => {
    setBusy(true)
    setError(null)
    try {
      setSettings(await rpc('settings.set', patch))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }, [])

  const chooseObjectivePreset = useCallback(
    async (presetOrCustom: ObjectivePreset | 'custom') => {
      if (presetOrCustom === 'custom') return
      await save({ objective: PRESETS[presetOrCustom] })
    },
    [save]
  )

  const updateCustomObjective = useCallback(
    async (partial: Partial<Objective>) => {
      if (!settings) return
      const current = settings.objective ?? DEFAULT_OBJECTIVE
      await save({ objective: normalise({ ...current, ...partial }) })
    },
    [save, settings]
  )

  const autoCompact = settings?.autoCompact ?? true
  const epochRolloutMode: FleetEpochRolloutMode = settings?.epochRolloutMode ?? 'conversations'
  const epochThresholdTokens = settings?.epochThresholdTokens ?? 500_000
  const epochThresholdPct = settings?.epochThresholdPct ?? 0.65
  const epochRolloutOnVendorCompact = settings?.epochRolloutOnVendorCompact ?? true
  const epochBriefMode: EpochBriefMode = settings?.epochBriefMode ?? 'hybrid'
  const epochInstructions = settings?.epochInstructions ?? ''
  const [epochInstDraft, setEpochInstDraft] = useState('')
  const [epochInstDirty, setEpochInstDirty] = useState(false)
  useEffect(() => {
    if (!epochInstDirty) setEpochInstDraft(epochInstructions)
  }, [epochInstructions, epochInstDirty])
  const autoPreempt = settings?.autoPreempt ?? true
  const autoOverrunPreempt = settings?.autoOverrunPreempt ?? true
  const spendCreditsPastLimit = settings?.spendCreditsPastLimit ?? false
  const autoRunawayStop = settings?.autoRunawayStop ?? false
  const summariseTitles = settings?.summariseTitles ?? false
  const autoWarmUsage = settings?.autoWarmUsage ?? true
  const autoResolveRetry = settings?.autoResolveRetry ?? true
  const directoryAccessMode: DirectoryAccessMode = settings?.directoryAccessMode ?? 'confirm'
  const modelExploration = settings?.modelExploration ?? false
  const modelExplorationRate = settings?.modelExplorationRate ?? 0.1
  const liveNarration = settings?.liveNarration ?? 'summary'
  const finishPolicy = settings?.finishPolicy ?? DEFAULT_FLEET_FINISH
  const sessionSharing = settings?.sessionSharing ?? DEFAULT_FLEET_SHARING
  const probeIntervalMinutes = settings?.probeIntervalMinutes ?? 5
  const idleProbeIntervalMinutes = settings?.idleProbeIntervalMinutes ?? 20
  const objective = settings?.objective ?? DEFAULT_OBJECTIVE
  const currentPreset = presetOf(objective)
  const disabled = busy || settings === null

  return (
    <div>
      {error && <div className="alert">{error}</div>}

      <div className="setting-list">
        <SettingRow
          title="Optimization objective"
          description="What the scheduler and cache clock weigh fleet-wide. Overridden per project and per task."
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Fleet optimization objective"
              value={currentPreset ?? 'custom'}
              disabled={disabled}
              onChange={(e) => void chooseObjectivePreset(e.target.value as ObjectivePreset | 'custom')}
            >
              {OBJECTIVE_PRESET_ORDER.map((p) => (
                <option key={p} value={p}>
                  {OBJECTIVE_PRESET_LABELS[p]}
                </option>
              ))}
              <option value="custom">custom weight vector</option>
            </select>
          }
        >
          {/* The preset labels already carry their weights, so the sliders appear only when there is
              no preset to read them off. */}
          {!currentPreset && (
            <>
              <ObjectiveSlider
                label="Cost"
                value={objective.cost}
                disabled={disabled}
                onChange={(cost) => void updateCustomObjective({ cost })}
              />
              <ObjectiveSlider
                label="Velocity"
                value={objective.velocity}
                disabled={disabled}
                onChange={(velocity) => void updateCustomObjective({ velocity })}
              />
              <ObjectiveSlider
                label="Quality"
                value={objective.quality}
                disabled={disabled}
                onChange={(quality) => void updateCustomObjective({ quality })}
              />
            </>
          )}
        </SettingRow>

        {/* ⛔ An information boundary, not a performance switch: an agent joining a conversation
            sees everything said in it, which is why sharing never crosses a project or an account
            and the description leads with who sees what rather than with the tokens it saves. */}
        <SettingRow
          title="Session sharing"
          description={
            sessionSharing === 'on'
              ? 'A task may join a conversation already open in the same project, on the same account, and sees everything said in it.'
              : 'Every task starts its own conversation. Nothing sees another task’s context.'
          }
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Fleet session sharing"
              value={sessionSharing}
              disabled={disabled}
              onChange={(e) => void save({ sessionSharing: e.target.value as SessionSharing })}
            >
              <option value="off">every task starts a new one</option>
              <option value="on">reuse one in the same project</option>
            </select>
          }
        />

        <SettingRow
          title="Finish policy"
          description={
            <>
              Default landing strategy for completed tasks. Anything not landed is kept and listed
              under <strong>Loose ends</strong>; nothing is discarded.
            </>
          }
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Fleet finish policy"
              value={finishPolicy}
              disabled={disabled}
              onChange={(e) => void save({ finishPolicy: e.target.value as FinishPolicy })}
            >
              {FINISH_ORDER.map((p) => (
                <option key={p} value={p}>
                  {FINISH_LABELS[p]}
                </option>
              ))}
            </select>
          }
        />

        <SettingRow
          title="Directory access requests"
          description={
            directoryAccessMode === 'trust'
              ? 'Agent requests for directories outside the workspace are approved automatically without confirmation, attaching the folder and restarting the run with it writable.'
              : 'When an agent asks for access to a directory outside its workspace, Warmstart pauses and shows a Yes / No card (with an optional rejection reason) before granting access.'
          }
          control={
            <SettingButtonSelect
              value={directoryAccessMode}
              aria-label="Directory access requests"
              disabled={disabled}
              onChange={(value) =>
                void save({ directoryAccessMode: value as DirectoryAccessMode })
              }
              options={[
                { value: 'confirm', label: 'Confirm' },
                { value: 'trust', label: 'Trust (auto-approve)' }
              ]}
            />
          }
        />

        <SettingRow
          title="Auto resolve & retry failed landings"
          description={
            autoResolveRetry
              ? 'When landing fails for a resolvable reason (conflicts, failing checks, uncommitted changes, or a blocked trunk), Warmstart automatically asks an agent once to resolve it and retry landing. A second failure waits for your review.'
              : 'Failed landings pause immediately for your review without starting an automatic recovery run. You can still trigger Resolve & retry manually on any task.'
          }
          control={
            <SettingSwitch
              label="Auto resolve & retry failed landings"
              on={autoResolveRetry}
              busy={disabled}
              onToggle={() => void save({ autoResolveRetry: !autoResolveRetry })}
            />
          }
        />

        {/* ⚠️ Off has to state its consequence: running out of room to *save* is the one loss that
            is not recoverable, so the row says where a session goes instead of compacting. */}
        <SettingRow
          title="Automatic compaction"
          description={
            autoCompact
              ? 'Automatically compacts session context when cost/token efficiency thresholds are met.'
              : 'The clock never compacts on its own; a session that reaches token limits hands off and closes instead.'
          }
          control={
            <SettingSwitch
              label="Automatic compaction"
              on={autoCompact}
              busy={disabled}
              onToggle={() => void save({ autoCompact: !autoCompact })}
            />
          }
        />

        <SettingRow
          title="Auto rollout (Epochs)"
          description="Start a fresh conversation inside the same task with a curated Epoch Brief when context hits the threshold, instead of compacting."
          control={
            <SettingButtonSelect
              value={epochRolloutMode}
              aria-label="Auto rollout mode"
              disabled={disabled}
              onChange={(value) => void save({ epochRolloutMode: value as FleetEpochRolloutMode })}
              options={[
                { value: 'conversations', label: FLEET_EPOCH_MODE_LABELS.conversations },
                { value: 'all', label: FLEET_EPOCH_MODE_LABELS.all },
                { value: 'off', label: FLEET_EPOCH_MODE_LABELS.off }
              ]}
            />
          }
        >
          {epochRolloutMode !== 'off' && (
            <div className="epoch-settings-inline">
              <label className="epoch-settings-field">
                <span>Threshold (k tokens)</span>
                <input
                  type="number"
                  className="text-input epoch-num-input"
                  min={50}
                  max={2000}
                  step={50}
                  disabled={disabled}
                  value={Math.round(epochThresholdTokens / 1000)}
                  aria-label="Epoch threshold in thousands of tokens"
                  onChange={(e) => {
                    const k = Number(e.target.value)
                    if (Number.isFinite(k) && k >= 50 && k <= 2000) {
                      void save({ epochThresholdTokens: Math.round(k) * 1000 })
                    }
                  }}
                />
              </label>
              <label className="epoch-settings-field">
                <span>Max % of model window</span>
                <input
                  type="number"
                  className="text-input epoch-num-input"
                  min={25}
                  max={95}
                  step={5}
                  disabled={disabled}
                  value={Math.round(epochThresholdPct * 100)}
                  aria-label="Epoch threshold max percent of model window"
                  onChange={(e) => {
                    const pct = Number(e.target.value)
                    if (Number.isFinite(pct) && pct >= 25 && pct <= 95) {
                      void save({ epochThresholdPct: pct / 100 })
                    }
                  }}
                />
              </label>
            </div>
          )}
        </SettingRow>

        {/* ⛔ Keep these as flat siblings in `.setting-list`, never inside `SettingRow` children:
            `.setting-row-extra` is capped at 360px for compact sliders, which shrunk these rows'
            top borders, wrapped descriptions, shifted controls left, and squeezed the textarea. */}
        {epochRolloutMode !== 'off' && (
          <>
            <SettingRow
              title="Epoch brief generation"
              description={EPOCH_BRIEF_MODE_LABELS[epochBriefMode]}
              control={
                <SettingButtonSelect
                  value={epochBriefMode}
                  aria-label="Epoch brief mode"
                  disabled={disabled}
                  onChange={(value) => void save({ epochBriefMode: value as EpochBriefMode })}
                  options={[
                    { value: 'hybrid', label: 'Hybrid (warm wrap-up)' },
                    { value: 'daemon', label: 'Daemon snapshot (0 tokens)' }
                  ]}
                />
              }
            />
            <SettingRow
              title="Roll out after vendor auto-compact"
              description="When a CLI performs its own auto-compaction/checkpoint (for example Antigravity ~260k), start a fresh epoch at the next turn boundary."
              control={
                <SettingSwitch
                  label="Roll out after vendor auto-compact"
                  on={epochRolloutOnVendorCompact}
                  busy={disabled}
                  onToggle={() =>
                    void save({ epochRolloutOnVendorCompact: !epochRolloutOnVendorCompact })
                  }
                />
              }
            />
            <div className="epoch-settings-instructions">
              <label className="setting-row-title" htmlFor="fleet-epoch-instructions">
                Default epoch rollout instructions
              </label>
              <textarea
                id="fleet-epoch-instructions"
                className="text-input"
                rows={2}
                disabled={disabled}
                value={epochInstDraft}
                placeholder="Optional guidance included in every Epoch Brief (what files to read first, conventions to keep…)"
                onChange={(e) => {
                  setEpochInstDraft(e.target.value)
                  setEpochInstDirty(true)
                }}
              />
              <div className="tbl-actions">
                <button
                  type="button"
                  className="btn btn--primary"
                  disabled={disabled || !epochInstDirty}
                  onClick={() => {
                    void save({ epochInstructions: epochInstDraft.trim() }).then(() =>
                      setEpochInstDirty(false)
                    )
                  }}
                >
                  Save instructions
                </button>
              </div>
            </div>
          </>
        )}

        <SettingRow
          title="Wrap up before a quota window closes"
          description={
            autoPreempt
              ? 'Commits and pauses runs approaching quota reset window, resuming automatically after reset.'
              : 'Runs continue until window resets, risking abrupt termination and uncommitted changes.'
          }
          control={
            <SettingSwitch
              label="Wrap up before a quota window closes"
              on={autoPreempt}
              busy={disabled}
              onToggle={() => void save({ autoPreempt: !autoPreempt })}
            />
          }
        />

        <SettingRow
          title="Preempt near 5-hour quota exhaustion"
          description={
            autoOverrunPreempt
              ? 'A run at 95% of the 5-hour window, or one warned in-stream, wraps up and parks until the reset instead of failing on a 429.'
              : 'Runs continue until quota is exhausted and fail on hard API errors.'
          }
          control={
            <SettingSwitch
              label="Preempt a run when 5-hour quota is near exhaustion"
              on={autoOverrunPreempt}
              busy={disabled}
              onToggle={() => void save({ autoOverrunPreempt: !autoOverrunPreempt })}
            />
          }
        />

        {/* ⛔ The only switch here that lets the fleet spend real money, so it is off by default and
            says so. ⚠️ It is also the only one that is inert on its own: it reaches a worker only
            where the vendor itself reports usage credits enabled on that account, which is why the
            description names both halves rather than promising something the switch cannot deliver
            alone. */}
        <SettingRow
          title="Spend usage credits past the plan limit"
          description={
            spendCreditsPastLimit
              ? 'A worker whose Allow credits switch is also on, and whose vendor reports credits enabled, is no longer wrapped up or held at the plan limit — work carries on and is billed against those credits. Accounts without that worker setting, without credits, or with monthly credits spent are unaffected.'
              : 'A run is wrapped up at the plan limit even on an account that has usage credits. Worker-level Allow credits switches are disabled until this safeguard is turned on.'
          }
          control={
            <SettingSwitch
              label="Let a run continue past the plan limit on credit-enabled accounts"
              on={spendCreditsPastLimit}
              busy={disabled}
              onToggle={() => void save({ spendCreditsPastLimit: !spendCreditsPastLimit })}
            />
          }
        />

        {/* ⛔ Off by default: the overrun is counted in raw tokens, which on these CLIs are ~98%
            cache reads and grow with how *long* a session is rather than how wasteful. */}
        <SettingRow
          title="Stop a run that is far past its estimate"
          description={
            autoRunawayStop
              ? 'Automatically terminates and flags runs exceeding 3× median token estimates.'
              : 'Runs are not stopped based on token overrun estimates.'
          }
          control={
            <SettingSwitch
              label="Stop a run that is far past its estimate"
              on={autoRunawayStop}
              busy={disabled}
              onToggle={() => void save({ autoRunawayStop: !autoRunawayStop })}
            />
          }
        />

        {/* ⚠️ A task's title *is* its prompt — sent to the agent verbatim — so this writes a label
            the UI reads and never touches the prompt itself. */}
        <SettingRow
          title="Ask the controller to name long tasks"
          description={
            summariseTitles
              ? 'Generates a concise task title for long prompts using a short background model call.'
              : 'Displays the first line of the prompt as the task title.'
          }
          control={
            <SettingSwitch
              label="Ask the controller to name long tasks"
              on={summariseTitles}
              busy={disabled}
              onToggle={() => void save({ summariseTitles: !summariseTitles })}
            />
          }
        />

        {/* ⚠️ The one switch that lets a quota probe bill: one tiny turn per silent streak, on a
            provider that publishes no usage until something has been spent in the window. */}
        <SettingRow
          title="Warm up accounts whose usage is unavailable"
          description={
            autoWarmUsage
              ? 'When a usage probe reads "Currently unavailable", it sends one very small turn on that account and reads the panel again — at most once until a reading arrives, and never while a run is using the account.'
              : 'A probe that reads "Currently unavailable" reports it and spends nothing; the Warm up button on the worker still sends the turn on request.'
          }
          control={
            <SettingSwitch
              label="Warm up accounts whose usage is unavailable"
              on={autoWarmUsage}
              busy={disabled}
              onToggle={() => void save({ autoWarmUsage: !autoWarmUsage })}
            />
          }
        />

        <SettingRow
          title="Explore alternative models"
          description={
            modelExploration
              ? `The scheduler occasionally dispatches tasks to an alternative routable model on the chosen worker (${Math.round(modelExplorationRate * 100)}% of eligible decisions) to measure fitness and price.`
              : 'The scheduler always dispatches to the highest-scoring model. No turns are spent exploring.'
          }
          control={
            <SettingSwitch
              label="Explore alternative models"
              on={modelExploration}
              busy={disabled}
              onToggle={() => void save({ modelExploration: !modelExploration })}
            />
          }
        >
          {modelExploration && (
            <div className="setting-row-slider">
              <label>Exploration rate</label>
              <input
                type="range"
                min="1"
                max="50"
                aria-label="Model exploration rate"
                value={Math.round(modelExplorationRate * 100)}
                disabled={disabled}
                onChange={(e) => void save({ modelExplorationRate: Number(e.target.value) / 100 })}
              />
              <span className="num">{Math.round(modelExplorationRate * 100)}%</span>
            </div>
          )}
        </SettingRow>

        {/* ⛔ What this buys is *smaller* than it sounds, and the description says so rather than
            selling it. Measured 2026-09-13 on claude 2.1.270: the flag does not carry the thinking
            words (the vendor sends an empty string for those either way) and does not carry the
            thinking token estimate (that arrives free on every turn). It carries the typing. */}
        <SettingRow
          title="Live narration"
          description={
            liveNarration === 'streaming'
              ? 'Streams agent output word by word in real time on supported CLIs. Uses more stream events; consumes no extra tokens.'
              : 'Displays completed messages, tool calls, and thinking phases.'
          }
          control={
            <SettingButtonSelect
              value={liveNarration}
              aria-label="Live narration"
              disabled={disabled}
              onChange={(value) =>
                void save({ liveNarration: value as 'summary' | 'streaming' })
              }
              options={[
                { value: 'summary', label: 'Summary' },
                { value: 'streaming', label: 'Streaming' }
              ]}
            />
          }
        />

        {/* ⛔ Two cadences, not one. A single interval had to serve an account spending its window
            right now and a fleet with nothing running, and it answered neither: the number said five
            minutes while the reading behind it could be two hours old. */}
        <SettingRow
          title="Quota probe while running"
          description="Polls CLI usage cache for active worker accounts via background process (zero tokens consumed)."
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Quota probe frequency while running"
              value={probeIntervalMinutes}
              disabled={disabled}
              onChange={(e) => void save({ probeIntervalMinutes: Number(e.target.value) })}
            >
              <option value={1}>Every 1 minute</option>
              <option value={2}>Every 2 minutes</option>
              <option value={5}>Every 5 minutes (default)</option>
              <option value={10}>Every 10 minutes</option>
              <option value={15}>Every 15 minutes</option>
              <option value={30}>Every 30 minutes</option>
              <option value={60}>Every 60 minutes</option>
            </select>
          }
        />

        <SettingRow
          title="Quota probe when idle"
          description={
            <>
              The longest an idle account&rsquo;s quota reading is left before it is <strong>refreshed</strong> —
              a short probe terminal that spends no tokens, one account at a time. Always runs{' '}
              <strong>within 30 seconds of the reset time</strong> for parked tasks and immediately after a
              rate-limit warning.
            </>
          }
          control={
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Quota probe frequency when idle"
              value={idleProbeIntervalMinutes}
              disabled={disabled}
              onChange={(e) => void save({ idleProbeIntervalMinutes: Number(e.target.value) })}
            >
              <option value={5}>Every 5 minutes</option>
              <option value={10}>Every 10 minutes</option>
              <option value={20}>Every 20 minutes (default)</option>
              <option value={30}>Every 30 minutes</option>
              <option value={60}>Every 60 minutes</option>
              <option value={120}>Every 2 hours</option>
            </select>
          }
        />
      </div>
    </div>
  )
}

function ObjectiveSlider({
  label,
  value,
  disabled,
  onChange
}: {
  label: string
  value: number
  disabled: boolean
  onChange: (next: number) => void
}): React.JSX.Element {
  return (
    <div className="setting-row-slider">
      <label>{label}</label>
      <input
        type="range"
        min="0"
        max="100"
        aria-label={`${label} weight`}
        value={Math.round(value * 100)}
        disabled={disabled}
        onChange={(e) => onChange(Number(e.target.value) / 100)}
      />
      <span className="num">{(value * 100).toFixed(0)}%</span>
    </div>
  )
}
