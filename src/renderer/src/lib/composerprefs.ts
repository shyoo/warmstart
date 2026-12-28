import {
  MAX_DEBATE_ROUNDS,
  MAX_DEBATE_SEATS,
  MIN_DEBATE_ROUNDS,
  MIN_DEBATE_SEATS,
  PRIORITY_ORDER,
  readFinishPolicy,
  type DebateExchange,
  type DebateSeat,
  type FinishPolicyChoice,
  type Priority,
  type SessionSharingChoice
} from '@shared/tasks'
import { asTierTag, cleanTags, classTag } from '@shared/modeltags'
import { MODEL_CLASSES } from '@shared/modelclass'
import { canWork, type WorkerRole } from '@shared/protocol'
import { appKey } from './storagekeys'

/**
 * What the new-task composer was left set to.
 *
 * ⛔ **Last-selected, not inherited.** The old form recomputed `inherit (commit, verify and merge
 * into main)` from the project on every open, so an operator who overrode the finish policy on one
 * task had to override it again on the next one, and again on the one after that — the fleet's
 * answer to *what do you usually want* was "whatever the project says", which is the one answer that
 * is never about the person typing. Inheritance still supplies the **first** value each control
 * shows, and the moment somebody picks something the pick is what comes back.
 *
 * ⚠️ `inherit` is therefore a real remembered value, not an absence: a composer left on it keeps
 * following its project as the project changes, and one moved off it stops. That difference is why
 * the pill draws the inherited answer in a dimmer colour rather than writing "(inherited)" beside it
 * — the state is worth showing, the word is not worth the width.
 *
 * ⛔ `localStorage`, on the precedent every other per-display preference here sets (`prefs.ts`), and
 * every access is guarded: it throws rather than returning null in real configurations, and a
 * preference is never worth a blank screen.
 */

const KEY = appKey('composer')

/**
 * What the composer files, as far as the *shape* of the thing goes.
 *
 * ⚠️ Four. `plan` is the goal-decomposition path (`task.plan`); `conversation` files an ordinary
 * task of kind `conversation` — the same dispatch, with the single-turn closing contract removed —
 * and `debate` files one through `task.debate`, which seats its roster in the same call.
 */
export type ComposerKind = 'task' | 'plan' | 'conversation' | 'debate'

/** Model and effort, as last chosen for one account. Empty string means *whatever it inherits*. */
export interface ModelChoice {
  model: string
  effort: string
  /**
   * What to do when no model is named, said out loud rather than inferred from the empty string.
   *
   * ⛔ **`auto` and `inherit` were the same blank before, and they are not the same instruction.**
   * With a routable-model allowlist on the account, filing with no model hands the choice to the
   * router — which is what an operator who picked *the account's default* off this pill did not ask
   * for, and the thread then reported a model they had never seen. `auto` is the default because it
   * is what every previously filed task did.
   *
   * ⚠️ Ignored while `model` is set: a pin is a mandate, and there is nothing left to police.
   */
  policy: ModelPolicy
  /**
   * Tags a pair must all carry when policy is `auto` (`@shared/modeltags`).
   *
   * ⚠️ A choice stored before tags carried `modelClass` — one of three — and is read back as that one
   * tag (`readByWorker`), so what an operator left selected still means what it meant.
   */
  modelTags?: string[]
}

/** `auto` — the scheduler scores the routable models. `inherit` — the account's own default. `smart` — the small judgment model picks the Auto tier. */
export type ModelPolicy = 'auto' | 'inherit' | 'smart'

/**
 * Whether the composer's Effort pill has anything honest to say.
 *
 * ⛔ **Auto Model has no one model to pick an effort for.** Effort belongs to whichever model
 * actually runs; a pin (`model` set) or `inherit` (the account's own configured default) both name
 * that model before dispatch, so a level chosen now applies to it. `auto` — any of the four Auto
 * Model variants — hands the choice to the router across every routable model on the account, and a
 * level offered against one arbitrary fallback (the account's plain default) would read as though it
 * applied no matter which model the router actually landed on, which it does not.
 */
export function showsEffortPicker(model: string, modelPolicy: ModelPolicy): boolean {
  return Boolean(model) || modelPolicy === 'inherit'
}

/** The model fields a composer row files into `constraints`. Absent means the scheduler's answer. */
export interface FiledModelChoice {
  model?: string
  modelPolicy?: 'inherit' | 'smart'
  modelTags?: string[]
  effort?: string
}

/**
 * What the composer's model and effort pills file, and nothing they are not showing.
 *
 * ⛔ **An effort the pill is not offering is never filed** (t811, 2026-09-28). The pick is remembered
 * per account, and moving from `Opus 5.5 · High` to `Auto Model (med)` hid the Effort pill
 * (`showsEffortPicker`) without clearing it: t809 and t810 went out as `modelClass: med,
 * effort: high` and ran Opus at `high`, the `high` class. The daemon now keeps a tagged row's own effort
 * (`tagBoundEffort`), and this is the other half: what was filed is what the pills said.
 *
 * ⚠️ `efforts` is the list the pill offers for the model that would run; a level outside it is a
 * leftover from another model, not a choice.
 */
export function filedModelChoice(input: {
  model: string
  modelPolicy: ModelPolicy
  modelTags?: readonly string[]
  effort: string
  efforts: readonly string[]
}): FiledModelChoice {
  const { model, modelPolicy, modelTags, effort, efforts } = input
  const showsEffort = showsEffortPicker(model, modelPolicy) && efforts.includes(effort)
  if (modelPolicy === 'smart' && !model) {
    return { modelPolicy: 'smart' }
  }
  return {
    ...(model ? { model } : {}),
    ...(modelPolicy === 'inherit' && !model ? { modelPolicy: 'inherit' as const } : {}),
    ...(modelTags && modelTags.length > 0 && !model && modelPolicy === 'auto' ? { modelTags: [...modelTags] } : {}),
    ...(effort && showsEffort ? { effort } : {})
  }
}

export interface ComposerPrefs {
  priority: Priority
  kind: ComposerKind
  finishPolicy: FinishPolicyChoice
  sessionSharing: SessionSharingChoice
  /** `''` is Auto — the scheduler picks. It is a choice, and it is remembered like any other. */
  workerId: string
  /**
   * The model and effort last chosen **per account**, keyed by worker id (`''` for Auto).
   *
   * ⛔ Not one remembered model. A model id belongs to exactly one CLI — `opus` means nothing to
   * Antigravity — so a single slot would hand the next account an id its adapter would fail to start
   * on, which is the same bug the old form avoided by clearing the field on every worker change.
   * Clearing loses the choice; keying by worker keeps it and still never crosses adapters.
   */
  byWorker: Record<string, ModelChoice>
  /**
   * What the **pieces** of a Plan & Split are set to, kept separately from the planner's own row.
   *
   * ⛔ **Decision D5, and the case that motivated Plan & Split at all: plan with one model, build
   * with another.** The planning turn wants a model that reads a repository well and asks good
   * questions; the pieces want whatever is cheapest that can follow a concrete instruction. One row
   * of settings would have forced them to be the same, which is the choice nobody wanted to make.
   *
   * ⚠️ Remembered on the same last-selected rule as the planner's row, and defaulted to inherit.
   */
  pieces: PiecePrefs
  /** What the Debate row was left set to. ⚠️ Same last-selected rule as every row above it. */
  debate: DebatePrefs
  /** Delegation toggle and tier/model restrictions for Single Task and Conversation filing. */
  delegation?: DelegationPrefs
}

export interface DelegationPrefs {
  on: boolean
  allowedTiers: string[]
  allowedModels: string[]
}

export const DEFAULT_DELEGATION_PREFS: DelegationPrefs = {
  on: true,
  allowedTiers: [],
  allowedModels: []
}

/**
 * The roster, the round budget, the exchange rule and the organizer — what the Debate row was left
 * set to.
 *
 * ⛔ **An ordered list of seats, not a set of candidate accounts.** `ChildDefaults.workerIds` is a
 * closed list the scheduler may pick *from*; a debate needs seat *i* to be exactly one (account,
 * model, effort), or three seats land on one account and it is still called a debate. A duplicate
 * triple is allowed here for the same reason the daemon allows it — a homogeneous debate is a thing
 * a one-account operator may want, and it is what the heterogeneity notice counts.
 *
 * ⚠️ **The organizer is not in here**, and that is deliberate: the organizer *is* the debate task,
 * so it is pinned by the row's own Worker and Model pills — `prefs.workerId` and `byWorker` — like
 * every other task this composer files. A second control setting the same field would be two places
 * for one answer, which is the shape the planner row already avoids.
 */
export interface DebatePrefs {
  seats: DebateSeat[]
  /** ⛔ The operator's cap. Nothing raises it; the organizer may only converge early. */
  rounds: number
  exchange: DebateExchange
}

export interface PiecePrefs {
  priority: Priority
  finishPolicy: FinishPolicyChoice
  sessionSharing: SessionSharingChoice
  workerId: string
  byWorker: Record<string, ModelChoice>
  /**
   * How many pieces the planner may file.
   *
   * ⛔ **One cap, and it is the one the operator sees.** `ROOT_MANDATE.maxChildren` was 5 while the
   * decomposition path capped at 8, so a split of six was refused with a message about a fan-out cap
   * nobody had set. This number is written into the task's mandate, so the number on the pill is the
   * number enforced.
   */
  maxChildren: number
}

/**
 * ⚠️ Every default is the *inherit* end of its control, because a fresh install has nothing to
 * remember and the resolved project answer is the honest thing to show. Only `priority` has a value
 * of its own — P2 is what `task.create` defaults to, and starting anywhere else would file a
 * different task than the one the daemon would have.
 */
export const DEFAULT_COMPOSER_PREFS: ComposerPrefs = {
  priority: 'P2',
  kind: 'task',
  finishPolicy: 'inherit',
  sessionSharing: 'inherit',
  workerId: '',
  byWorker: {},
  pieces: {
    priority: 'P2',
    finishPolicy: 'inherit',
    sessionSharing: 'inherit',
    workerId: '',
    byWorker: {},
    maxChildren: 5
  },
  debate: {
    // ⚠️ Two empty seats rather than none: the row opens showing the smallest legal debate, so what
    // a person meets is a roster to fill in rather than a control that says nothing can be filed.
    seats: [
      { workerId: '', model: null, effort: null },
      { workerId: '', model: null, effort: null }
    ],
    // ⚠️ Three, which is where the published gain still lives. Rounds 4–5 are offered behind the
    // diminishing-return notice rather than being the default anybody lands on by accident.
    rounds: 3,
    exchange: 'full'
  },
  delegation: {
    on: true,
    allowedTiers: [],
    allowedModels: []
  }
}

function readDelegationPrefs(raw: unknown): DelegationPrefs {
  const d = DEFAULT_DELEGATION_PREFS
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return { on: d.on, allowedTiers: [], allowedModels: [] }
  }
  const p = raw as Record<string, unknown>
  return {
    on: typeof p.on === 'boolean' ? p.on : d.on,
    allowedTiers: Array.isArray(p.allowedTiers)
      ? cleanTags(p.allowedTiers.filter((t): t is string => typeof t === 'string').map(asTierTag))
      : [],
    allowedModels: Array.isArray(p.allowedModels)
      ? Array.from(
          new Set(
            p.allowedModels
              .filter((m): m is string => typeof m === 'string')
              .map((m) => m.trim())
              .filter((m) => m.length > 0)
          )
        )
      : []
  }
}

/** ⚠️ Field by field, and clamped rather than rejected — the rule `readPieces` already keeps. */
function readDebatePrefs(raw: unknown): DebatePrefs {
  const d = DEFAULT_COMPOSER_PREFS.debate
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return { ...d, seats: d.seats.map((s) => ({ ...s })) }
  const p = raw as Record<string, unknown>
  const seats = Array.isArray(p.seats)
    ? p.seats
        .filter((s): s is Record<string, unknown> => !!s && typeof s === 'object')
        .slice(0, MAX_DEBATE_SEATS)
        .map((s) => ({
          workerId: typeof s.workerId === 'string' ? s.workerId : '',
          model: typeof s.model === 'string' && s.model ? s.model : null,
          effort: typeof s.effort === 'string' && s.effort ? s.effort : null,
          ...(typeof s.lens === 'string' && s.lens.trim() ? { lens: s.lens } : {})
        }))
    : []
  // ⚠️ Topped up to the floor rather than reset: a stored roster of one is a setting from a build
  // that allowed one, and the honest repair is the nearest legal value.
  while (seats.length < MIN_DEBATE_SEATS) seats.push({ workerId: '', model: null, effort: null })
  const rounds = typeof p.rounds === 'number' && Number.isFinite(p.rounds) ? Math.round(p.rounds) : d.rounds
  return {
    seats,
    rounds: Math.min(MAX_DEBATE_ROUNDS, Math.max(MIN_DEBATE_ROUNDS, rounds)),
    exchange: p.exchange === 'digest' ? 'digest' : 'full'
  }
}

function isPriority(v: unknown): v is Priority {
  return typeof v === 'string' && v in PRIORITY_ORDER
}

function isSharing(v: unknown): v is SessionSharingChoice {
  return v === 'on' || v === 'off' || v === 'inherit'
}

function readByWorker(raw: unknown): Record<string, ModelChoice> {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {}
  const out: Record<string, ModelChoice> = {}
  for (const [workerId, value] of Object.entries(raw as Record<string, unknown>)) {
    if (!value || typeof value !== 'object') continue
    const { model, effort, policy, modelClass, modelTags } = value as {
      model?: unknown
      effort?: unknown
      policy?: unknown
      modelClass?: unknown
      modelTags?: unknown
    }
    // ⛔ `modelTags` wins; a choice stored as `modelClass` becomes that one tag, so an operator's
    // saved "Auto Model (Med)" still resolves Med after the upgrade. An unknown class is dropped.
    const legacy = MODEL_CLASSES.find((c) => c === modelClass)
    const tags = Array.isArray(modelTags) ? cleanTags(modelTags) : legacy ? [classTag(legacy)] : []
    out[workerId] = {
      model: typeof model === 'string' ? model : '',
      effort: typeof effort === 'string' ? effort : '',
      // ⚠️ Anything unreadable — including every choice stored before this field existed — is `auto`,
      // which is what those choices did.
      policy: policy === 'inherit' ? 'inherit' : policy === 'smart' ? 'smart' : 'auto',
      ...(tags.length > 0 ? { modelTags: tags } : {})
    }
  }
  return out
}

/** ⚠️ Field by field, like the row above it: an unreadable piece setting must not reset the rest. */
function readPieces(raw: unknown): PiecePrefs {
  const d = DEFAULT_COMPOSER_PREFS.pieces
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return { ...d, byWorker: {} }
  const p = raw as Record<string, unknown>
  const cap = typeof p.maxChildren === 'number' ? Math.round(p.maxChildren) : d.maxChildren
  return {
    priority: isPriority(p.priority) ? p.priority : d.priority,
    finishPolicy: readFinishPolicy(p.finishPolicy) ?? d.finishPolicy,
    sessionSharing: isSharing(p.sessionSharing) ? p.sessionSharing : d.sessionSharing,
    workerId: typeof p.workerId === 'string' ? p.workerId : '',
    byWorker: readByWorker(p.byWorker),
    // ⚠️ Clamped rather than rejected. A stored 40 is a setting from a build that allowed one, and
    // the honest repair is the nearest legal value, not a silent reset to the default.
    maxChildren: Math.min(MAX_PIECES, Math.max(MIN_PIECES, Number.isFinite(cap) ? cap : d.maxChildren))
  }
}

/** The bounds the fan-out pill offers. ⛔ `MIN` is 2: a split of one is refused by the daemon. */
export const MIN_PIECES = 2
export const MAX_PIECES = 8

/**
 * What the composer was left set to, with anything unreadable replaced field by field.
 *
 * ⛔ **Per field, never the whole record.** A stored finish policy that has since been renamed must
 * not throw away the worker, the priority and every remembered model beside it — that would reset a
 * composer somebody had tuned, with nothing in the UI to say why. This is the same rule `readViews`
 * follows for a bucket that aged out.
 */
export function readComposerPrefs(): ComposerPrefs {
  try {
    if (typeof window === 'undefined' || !window.localStorage) return { ...DEFAULT_COMPOSER_PREFS }
    const raw = window.localStorage.getItem(KEY)
    if (!raw) return { ...DEFAULT_COMPOSER_PREFS }
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return { ...DEFAULT_COMPOSER_PREFS }
    }
    const p = parsed as Record<string, unknown>
    return {
      priority: isPriority(p.priority) ? p.priority : DEFAULT_COMPOSER_PREFS.priority,
      kind:
        p.kind === 'plan' ||
        p.kind === 'task' ||
        p.kind === 'conversation' ||
        p.kind === 'debate'
          ? p.kind
          : DEFAULT_COMPOSER_PREFS.kind,
      // ⚠️ Through `readFinishPolicy`, so a config written before `agent-lands` was renamed still
      // comes back meaning what it meant when it was chosen.
      finishPolicy: readFinishPolicy(p.finishPolicy) ?? DEFAULT_COMPOSER_PREFS.finishPolicy,
      sessionSharing: isSharing(p.sessionSharing)
        ? p.sessionSharing
        : DEFAULT_COMPOSER_PREFS.sessionSharing,
      workerId: typeof p.workerId === 'string' ? p.workerId : '',
      byWorker: readByWorker(p.byWorker),
      pieces: readPieces(p.pieces),
      debate: readDebatePrefs(p.debate),
      delegation: readDelegationPrefs(p.delegation)
    }
  } catch {
    return { ...DEFAULT_COMPOSER_PREFS }
  }
}

export function writeComposerPrefs(prefs: ComposerPrefs): void {
  try {
    if (typeof window === 'undefined' || !window.localStorage) return
    window.localStorage.setItem(KEY, JSON.stringify(prefs))
  } catch {
    // A preference that cannot be saved is not an error worth showing anybody.
  }
}

/**
 * The accounts the Worker pill may pin: switched on and able to take work.
 *
 * ⛔ One list for the pill's menu **and** for deciding whether a remembered pin still stands. They
 * were two tests once, and the second one was missing (t969 ← t986).
 */
export function pinnableOf<W extends { enabled: boolean; role: WorkerRole }>(workers: readonly W[]): W[] {
  return workers.filter((w) => w.enabled && canWork(w.role))
}

/**
 * The pin a task is filed with: the remembered account if it can still take work, else none.
 *
 * ⛔ **What is filed is what is drawn.** `prefs.workerId` outlives the account's state. Once that
 * account is disabled the pill reads *Auto Worker* (its label comes from the pinnable list), so the
 * stored id is a pin the operator cannot see — and filing it made t986 wait for a worker that was
 * switched off. Every submit path and every per-account remembered choice reads this, never the
 * raw preference. The stored id is left alone, so re-enabling the account restores the pin the pill
 * will then show again.
 */
export function livePin(workerId: string, pinnable: ReadonlyArray<{ id: string }>): string {
  return workerId && pinnable.some((w) => w.id === workerId) ? workerId : ''
}

/** What this account was last run with. Absent is no model, no effort, and the router's choice. */
export function modelChoiceFor(
  prefs: Pick<ComposerPrefs, 'byWorker'>,
  workerId: string
): ModelChoice {
  return prefs.byWorker[workerId] ?? { model: '', effort: '', policy: 'auto' }
}

/** The pieces row's own per-account model memory. ⚠️ Same rule, separate store — see `PiecePrefs`. */
export function rememberPieceModelChoice(
  prefs: ComposerPrefs,
  workerId: string,
  choice: ModelChoice
): ComposerPrefs {
  return {
    ...prefs,
    pieces: { ...prefs.pieces, byWorker: { ...prefs.pieces.byWorker, [workerId]: { ...choice } } }
  }
}

/**
 * Record a model/effort pick against the account it was made for.
 *
 * ⚠️ Pure, and returns a new record: the composer holds its prefs in React state and writes them
 * through one place, so mutating the object it is rendering from would leave the pill showing the
 * old value until something unrelated re-rendered it.
 */
export function rememberModelChoice(
  prefs: ComposerPrefs,
  workerId: string,
  choice: ModelChoice
): ComposerPrefs {
  return { ...prefs, byWorker: { ...prefs.byWorker, [workerId]: { ...choice } } }
}
