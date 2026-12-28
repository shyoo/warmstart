import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { afterEach, describe, expect, it } from 'vitest'
import type { WorkerRole } from '@shared/protocol'
import {
  DEFAULT_COMPOSER_PREFS,
  filedModelChoice,
  livePin,
  modelChoiceFor,
  pinnableOf,
  readComposerPrefs,
  rememberModelChoice,
  showsEffortPicker,
  writeComposerPrefs
} from './composerprefs.js'

/**
 * ⛔ The interesting cases are the damaged ones, not the round trip. This record is the only thing
 * standing between an operator and re-choosing five controls on every task they file, and the two
 * ways it can fail are opposite: forgetting everything because one field aged out, and handing an
 * account a model id belonging to a different CLI.
 */
const stub = (store: Record<string, string> | null, throws = false): void => {
  const storage = {
    getItem: (k: string) => {
      if (throws) throw new Error('site data disabled')
      return store?.[k] ?? null
    },
    setItem: (k: string, v: string) => {
      if (throws) throw new Error('site data disabled')
      if (store) store[k] = v
    }
  }
  ;(globalThis as { window?: unknown }).window = { localStorage: store === null ? null : storage }
}

describe('what the new-task composer was left set to', () => {
  afterEach(() => {
    delete (globalThis as { window?: unknown }).window
  })

  it('starts on inherit everywhere, because a fresh install has nothing to remember', () => {
    stub({})
    expect(readComposerPrefs()).toEqual(DEFAULT_COMPOSER_PREFS)
    expect(readComposerPrefs().finishPolicy).toBe('inherit')
    expect(readComposerPrefs().sessionSharing).toBe('inherit')
  })

  it('⛔ remembers the pieces row separately from the planner’s own', () => {
    const store: Record<string, string> = {}
    stub(store)
    const prefs = readComposerPrefs()
    writeComposerPrefs({
      ...prefs,
      workerId: 'w-opus',
      pieces: { ...prefs.pieces, workerId: 'w-haiku', maxChildren: 7, finishPolicy: 'commit-only' }
    })
    const back = readComposerPrefs()
    // "Plan with one model, build with another" is the case Plan & Split exists for; one row of
    // settings would have forced the planner and its pieces onto the same account.
    expect(back.workerId).toBe('w-opus')
    expect(back.pieces.workerId).toBe('w-haiku')
    expect(back.pieces.maxChildren).toBe(7)
    expect(back.pieces.finishPolicy).toBe('commit-only')
  })

  it('⚠️ clamps a stored fan-out from a build that allowed a different range', () => {
    const store: Record<string, string> = {}
    stub(store)
    const prefs = readComposerPrefs()
    writeComposerPrefs({ ...prefs, pieces: { ...prefs.pieces, maxChildren: 40 } })
    expect(readComposerPrefs().pieces.maxChildren).toBe(8)
    writeComposerPrefs({ ...prefs, pieces: { ...prefs.pieces, maxChildren: 1 } })
    // The floor is the daemon's own rule: a split of one is refused.
    expect(readComposerPrefs().pieces.maxChildren).toBe(2)
  })

  it('keeps the planner’s row when the pieces row is unreadable', () => {
    const store: Record<string, string> = { 'warmstart.composer': JSON.stringify({
      priority: 'P0',
      workerId: 'w-opus',
      pieces: 'not an object'
    }) }
    stub(store)
    const back = readComposerPrefs()
    expect(back.priority).toBe('P0')
    expect(back.workerId).toBe('w-opus')
    expect(back.pieces).toEqual(DEFAULT_COMPOSER_PREFS.pieces)
  })

  it('comes back with what was last chosen', () => {
    const store: Record<string, string> = {}
    stub(store)
    writeComposerPrefs({
      priority: 'P0',
      kind: 'plan',
      finishPolicy: 'commit-only',
      sessionSharing: 'on',
      pieces: { ...DEFAULT_COMPOSER_PREFS.pieces },
      debate: { ...DEFAULT_COMPOSER_PREFS.debate },
      workerId: 'w-claude',
      byWorker: { 'w-claude': { model: 'claude-opus-5', effort: 'high', policy: 'auto' } }
    })
    const back = readComposerPrefs()
    expect(back.priority).toBe('P0')
    expect(back.kind).toBe('plan')
    expect(back.finishPolicy).toBe('commit-only')
    expect(back.sessionSharing).toBe('on')
    expect(back.workerId).toBe('w-claude')
    expect(modelChoiceFor(back, 'w-claude')).toEqual({
      model: 'claude-opus-5',
      effort: 'high',
      policy: 'auto'
    })
  })

  it('⛔ remembers *which* answer was given when no model was named', () => {
    // Auto and the account's own default are both "no model", and they are not the same
    // instruction: with a routable-model allowlist on the account, one hands the choice to the
    // router and the other does not. A composer that forgot which was picked would file the wrong
    // one every time it reopened.
    const store: Record<string, string> = {}
    stub(store)
    const prefs = rememberModelChoice(DEFAULT_COMPOSER_PREFS, 'w-codex', {
      model: '',
      effort: '',
      policy: 'inherit'
    })
    writeComposerPrefs(prefs)
    expect(modelChoiceFor(readComposerPrefs(), 'w-codex').policy).toBe('inherit')
  })

  it('reads a finish policy written under its old name', () => {
    stub({
      'warmstart.composer': JSON.stringify({ finishPolicy: 'agent-lands' })
    })
    // ⛔ Not `inherit`. `agent-lands` meant *push the trunk* when it was chosen, and a rename must
    // not quietly turn somebody's remembered choice into a different one.
    expect(readComposerPrefs().finishPolicy).toBe('commit-and-push')
  })

  it('remembers conversation, which is a kind the composer files', () => {
    stub({
      'warmstart.composer': JSON.stringify({ kind: 'conversation' })
    })
    expect(readComposerPrefs().kind).toBe('conversation')
  })

  it('falls back legacy Plan & Execute preferences cleanly to Single Task', () => {
    stub({ 'warmstart.composer': JSON.stringify({ kind: 'execute', priority: 'P1' }) })
    const back = readComposerPrefs()
    expect(back.kind).toBe('task')
    expect(back.priority).toBe('P1')
  })

  it('drops only the field it cannot read, never the record around it', () => {
    stub({
      'warmstart.composer': JSON.stringify({
        priority: 'P9',
        // ⚠️ `multi-task` and not `conversation`: conversation is a real kind now, and a test whose
        // "unreadable" example quietly became readable would go on passing while asserting nothing.
        kind: 'multi-task',
        finishPolicy: 'nonsense',
        sessionSharing: 'maybe',
        workerId: 'w-codex',
        byWorker: { 'w-codex': { model: 'gpt-5.6-terra', effort: 'medium' } }
      })
    })
    const back = readComposerPrefs()
    expect(back.priority).toBe('P2')
    expect(back.kind).toBe('task')
    expect(back.finishPolicy).toBe('inherit')
    expect(back.sessionSharing).toBe('inherit')
    // ⭐ The half that survived is the point: an aged-out policy must not cost somebody their
    // pinned account and its model.
    expect(back.workerId).toBe('w-codex')
    // ⚠️ `policy` back as `auto`: this record was written before the field existed, and `auto` is
    // what it did.
    expect(modelChoiceFor(back, 'w-codex')).toEqual({
      model: 'gpt-5.6-terra',
      effort: 'medium',
      policy: 'auto'
    })
  })

  it('keeps a model against the account it was chosen for, and offers none for any other', () => {
    const prefs = rememberModelChoice(DEFAULT_COMPOSER_PREFS, 'w-claude', {
      model: 'claude-opus-5',
      effort: 'high',
      policy: 'auto'
    })
    expect(modelChoiceFor(prefs, 'w-claude')).toEqual({
      model: 'claude-opus-5',
      effort: 'high',
      policy: 'auto'
    })
    // ⛔ A model id belongs to one CLI. An account nobody has chosen a model for inherits, and never
    // borrows the last one somebody picked somewhere else.
    expect(modelChoiceFor(prefs, 'w-agy')).toEqual({ model: '', effort: '', policy: 'auto' })
    expect(modelChoiceFor(prefs, '')).toEqual({ model: '', effort: '', policy: 'auto' })
    // Pure: the record it was given is untouched.
    expect(DEFAULT_COMPOSER_PREFS.byWorker).toEqual({})
  })

  it('survives a profile that refuses storage at all', () => {
    stub(null)
    expect(readComposerPrefs()).toEqual(DEFAULT_COMPOSER_PREFS)
    expect(() => writeComposerPrefs(DEFAULT_COMPOSER_PREFS)).not.toThrow()
    stub({}, true)
    expect(readComposerPrefs()).toEqual(DEFAULT_COMPOSER_PREFS)
    expect(() => writeComposerPrefs(DEFAULT_COMPOSER_PREFS)).not.toThrow()
  })

  /**
   * The Debate row, which remembers more than any other: a roster is an *ordered* list of seats,
   * and losing its order would file seat 2's model against seat 1's account.
   */
  describe('the debate row', () => {
    it('round-trips the roster, the rounds and the exchange rule', () => {
      const store: Record<string, string> = {}
      stub(store)
      writeComposerPrefs({
        ...DEFAULT_COMPOSER_PREFS,
        kind: 'debate',
        debate: {
          seats: [
            { workerId: 'w-claude', model: 'claude-opus-5', effort: 'high' },
            { workerId: 'w-codex', model: 'gpt-5.6', effort: null }
          ],
          rounds: 2,
          exchange: 'digest'
        }
      })
      const back = readComposerPrefs()
      expect(back.kind).toBe('debate')
      expect(back.debate.seats).toEqual([
        { workerId: 'w-claude', model: 'claude-opus-5', effort: 'high' },
        { workerId: 'w-codex', model: 'gpt-5.6', effort: null }
      ])
      expect(back.debate.rounds).toBe(2)
      expect(back.debate.exchange).toBe('digest')
    })

    // ⚠️ A lens is remembered with its seat; the composer decides at filing whether it is offered.
    it('remembers a seat’s lens and forgets a blank one', () => {
      const store: Record<string, string> = {}
      stub(store)
      writeComposerPrefs({
        ...DEFAULT_COMPOSER_PREFS,
        kind: 'debate',
        debate: {
          seats: [
            { workerId: 'w-claude', model: null, effort: null, lens: 'the admission path' },
            { workerId: 'w-claude', model: null, effort: null, lens: '   ' }
          ],
          rounds: 3,
          exchange: 'full'
        }
      })
      const back = readComposerPrefs()
      expect(back.debate.seats[0]?.lens).toBe('the admission path')
      expect(back.debate.seats[1]).not.toHaveProperty('lens')
    })

    // ⛔ The organizer is the debate task itself, pinned by the row's own Worker and Model pills.
    // A second remembered slot for it would be two places holding one answer.
    it('keeps no organizer of its own — that is the task’s own worker pin', () => {
      expect(DEFAULT_COMPOSER_PREFS.debate).not.toHaveProperty('organizerWorkerId')
    })

    // ⚠️ Clamped and topped up rather than reset, the rule `readPieces` already keeps: a stored
    // setting from a build with different bounds is repaired to the nearest legal value.
    it('tops a short roster up to two seats and clamps the rounds into range', () => {
      stub({
        'warmstart.composer': JSON.stringify({
          debate: { seats: [{ workerId: 'w-claude' }], rounds: 40, exchange: 'nonsense' }
        })
      })
      const back = readComposerPrefs()
      expect(back.debate.seats).toHaveLength(2)
      expect(back.debate.seats[0]?.workerId).toBe('w-claude')
      expect(back.debate.seats[1]?.workerId).toBe('')
      expect(back.debate.rounds).toBe(5)
      // ⚠️ Anything unreadable is `full`, which is what every debate filed before this field did.
      expect(back.debate.exchange).toBe('full')
    })

    it('never keeps more seats than the daemon would accept', () => {
      stub({
        'warmstart.composer': JSON.stringify({
          debate: { seats: Array.from({ length: 9 }, () => ({ workerId: 'w-claude' })) }
        })
      })
      expect(readComposerPrefs().debate.seats).toHaveLength(5)
    })

    it('falls back to the whole default row when the stored one is not a record', () => {
      stub({ 'warmstart.composer': JSON.stringify({ priority: 'P0', debate: 'nope' }) })
      const back = readComposerPrefs()
      expect(back.priority).toBe('P0')
      expect(back.debate).toEqual(DEFAULT_COMPOSER_PREFS.debate)
    })
  })

  it('remembers and restores modelTags in byWorker', () => {
    const store: Record<string, string> = {}
    stub(store)
    writeComposerPrefs({
      ...DEFAULT_COMPOSER_PREFS,
      byWorker: {
        'w-claude': { model: '', effort: '', policy: 'auto', modelTags: ['High', 'ZDR'] }
      }
    })
    const back = readComposerPrefs()
    expect(back.byWorker['w-claude']?.modelTags).toEqual(['High', 'ZDR'])
    expect(back.byWorker['w-claude']?.policy).toBe('auto')
  })

  it('⛔ reads a choice saved as one class as that one tag, so a saved Auto Model (med) is still Med', () => {
    const store: Record<string, string> = {}
    stub(store)
    // Exactly the shape the previous build wrote, under the key this build reads.
    writeComposerPrefs(DEFAULT_COMPOSER_PREFS)
    const key = Object.keys(store)[0]!
    store[key] = JSON.stringify({
      byWorker: {
        'w-a': { model: '', effort: '', policy: 'auto', modelClass: 'med' },
        'w-b': { model: '', effort: '', policy: 'auto', modelClass: 'ultra' },
        'w-c': { model: '', effort: '', policy: 'auto', modelClass: 'low', modelTags: ['Audio', ' audio '] },
        'w-d': { model: '', effort: '', policy: 'auto' }
      }
    })
    const back = readComposerPrefs().byWorker
    expect(back['w-a']?.modelTags).toEqual(['Med'])
    // An unknown class is dropped, never turned into a tag nobody typed.
    expect(back['w-b']?.modelTags).toBeUndefined()
    // Tags written by this build win over a leftover class, and are tidied.
    expect(back['w-c']?.modelTags).toEqual(['Audio'])
    expect(back['w-d']?.modelTags).toBeUndefined()
    expect('modelClass' in (back['w-a'] ?? {})).toBe(false)
  })

  it('ignores a stored shape that is not a record', () => {
    stub({ 'warmstart.composer': '["nope"]' })
    expect(readComposerPrefs()).toEqual(DEFAULT_COMPOSER_PREFS)
    stub({ 'warmstart.composer': 'not json at all' })
    expect(readComposerPrefs()).toEqual(DEFAULT_COMPOSER_PREFS)
    stub({ 'warmstart.composer': JSON.stringify({ byWorker: 'w-claude' }) })
    expect(readComposerPrefs().byWorker).toEqual({})
  })
})

describe('showsEffortPicker', () => {
  it('hides the effort pill for Auto Model, which has no one model to set a level on', () => {
    expect(showsEffortPicker('', 'auto')).toBe(false)
  })

  it('shows it once a model is actually pinned, even under the "auto" policy field', () => {
    expect(showsEffortPicker('claude-opus-5', 'auto')).toBe(true)
  })

  it('shows it for Inherit, which names one known model — the account default', () => {
    expect(showsEffortPicker('', 'inherit')).toBe(true)
  })
})

describe('filedModelChoice (t811)', () => {
  const OPUS_LEVELS = ['low', 'medium', 'high', 'xhigh', 'max']

  it('⛔ t809/t810: Auto Model (med) files the class and never the remembered effort it hides', () => {
    // How the composer got there: Opus 5.5 at High pinned, then Auto Model (med) picked. The pick
    // carried the effort into the remembered choice while the Effort pill disappeared.
    let prefs = rememberModelChoice(DEFAULT_COMPOSER_PREFS, 'w-claude', {
      model: 'claude-opus-5-5',
      effort: 'high',
      policy: 'auto'
    })
    const pinned = modelChoiceFor(prefs, 'w-claude')
    prefs = rememberModelChoice(prefs, 'w-claude', { model: '', effort: pinned.effort, policy: 'auto', modelTags: ['Med'] })
    const auto = modelChoiceFor(prefs, 'w-claude')
    expect(auto.effort).toBe('high')

    const filed = filedModelChoice({
      model: auto.model,
      modelPolicy: auto.policy,
      modelTags: auto.modelTags,
      effort: auto.effort,
      efforts: OPUS_LEVELS
    })
    expect(filed).toEqual({ modelTags: ['Med'] })
  })

  it('files no effort for any Auto Model, whatever its tags', () => {
    for (const modelTags of [undefined, ['High'], ['Med'], ['Low'], ['High', 'ZDR']] as const) {
      const filed = filedModelChoice({ model: '', modelPolicy: 'auto', modelTags, effort: 'max', efforts: OPUS_LEVELS })
      expect(filed.effort).toBeUndefined()
      expect(filed).toEqual(modelTags ? { modelTags } : {})
    }
  })

  it('files a pinned model with the effort its pill is showing', () => {
    expect(
      filedModelChoice({ model: 'claude-opus-5-5', modelPolicy: 'auto', effort: 'high', efforts: OPUS_LEVELS })
    ).toEqual({ model: 'claude-opus-5-5', effort: 'high' })
  })

  it("files Inherit with the effort chosen for the account's default", () => {
    expect(filedModelChoice({ model: '', modelPolicy: 'inherit', effort: 'xhigh', efforts: OPUS_LEVELS })).toEqual({
      modelPolicy: 'inherit',
      effort: 'xhigh'
    })
  })

  it('drops a level the pinned model does not offer', () => {
    expect(filedModelChoice({ model: 'claude-haiku-4-5', modelPolicy: 'auto', effort: 'high', efforts: [] })).toEqual({
      model: 'claude-haiku-4-5'
    })
  })

  it('never files tags beside a pinned model or under Inherit', () => {
    expect(
      filedModelChoice({ model: 'claude-opus-5-5', modelPolicy: 'auto', modelTags: ['Med'], effort: '', efforts: OPUS_LEVELS })
    ).toEqual({ model: 'claude-opus-5-5' })
    expect(filedModelChoice({ model: '', modelPolicy: 'inherit', modelTags: ['Med'], effort: '', efforts: [] })).toEqual({
      modelPolicy: 'inherit'
    })
  })

  it('files nothing for plain Auto with no effort, so `constraints` stays absent', () => {
    expect(filedModelChoice({ model: '', modelPolicy: 'auto', effort: '', efforts: OPUS_LEVELS })).toEqual({})
  })
})

/**
 * t969 ← t986: the composer remembered ClaudeThird, ClaudeThird was switched off, the Worker pill drew
 * *Auto Worker* — and the task was filed pinned to ClaudeThird anyway, where it waited until a person
 * read *Cannot start as filed*. ⛔ What is filed must be what is drawn.
 */
describe('a remembered worker pin that can no longer take work (t969)', () => {
  const w = (id: string, enabled: boolean, role: WorkerRole = 'worker') => ({ id, enabled, role })
  const fleet = [w('first', true), w('third', false), w('judge', true, 'controller'), w('both', true, 'both'), w('none', true, 'none')]

  it('offers only accounts that are on and take work', () => {
    expect(pinnableOf(fleet).map((x) => x.id)).toEqual(['first', 'both'])
    expect(pinnableOf([])).toEqual([])
  })

  it('keeps a pin on an account that is on', () => {
    expect(livePin('first', pinnableOf(fleet))).toBe('first')
    expect(livePin('both', pinnableOf(fleet))).toBe('both')
  })

  it('files Auto Worker for a pin on every kind of account the pill would not offer', () => {
    const pinnable = pinnableOf(fleet)
    for (const id of ['third', 'judge', 'none', 'deleted-long-ago']) {
      expect(livePin(id, pinnable), id).toBe('')
    }
  })

  it('files Auto Worker when nothing is remembered, and while the fleet has not loaded', () => {
    expect(livePin('', pinnableOf(fleet))).toBe('')
    expect(livePin('first', [])).toBe('')
  })

  it('follows the account back on when it is re-enabled, because the stored id is not rewritten', () => {
    const stored = 'third'
    expect(livePin(stored, pinnableOf(fleet))).toBe('')
    const back = fleet.map((x) => (x.id === 'third' ? { ...x, enabled: true } : x))
    expect(livePin(stored, pinnableOf(back))).toBe('third')
  })

  describe('NewTask wiring', () => {
    // React-bound with no hook host at L1, so pinned at source level (as threaddetail.test.ts does).
    // Filing `prefs.workerId` on any path turns this red.
    const source = readFileSync(
      fileURLToPath(new URL('../components/NewTask.tsx', import.meta.url)),
      'utf8'
    )

    it('reads the raw preference only to derive the live pin, and to write a newly chosen one', () => {
      const uses = source.split(/\r?\n/).filter((line) => line.includes('prefs.workerId') && !line.trim().startsWith('//'))
      expect(uses.map((l) => l.trim())).toEqual([
        'const pinId = livePin(prefs.workerId, pinnable)'
      ])
    })

    it('files the live pin on task.create, task.plan and task.debate, and offers the same list it checks', () => {
      expect(source).toContain('const pinnable = pinnableOf(fleet.map((e) => e.worker))')
      expect(source.match(/\.\.\.\(pinId \? \{ workerId: pinId \} : \{\}\)/g)).toHaveLength(3)
      expect(source).toContain('organizerWorkerId: pinId || null')
    })
  })
})

describe('delegation preferences persistence', () => {
  afterEach(() => {
    delete (globalThis as { window?: unknown }).window
  })

  it('defaults delegation to on with empty tier/model lists and survives damaged entries', () => {
    stub({})
    expect(readComposerPrefs().delegation).toEqual({
      on: true,
      allowedTiers: [],
      allowedModels: []
    })

    stub({
      'warmstart.composer': JSON.stringify({
        priority: 'P1',
        delegation: 'corrupt'
      })
    })
    const repaired = readComposerPrefs()
    expect(repaired.priority).toBe('P1')
    expect(repaired.delegation).toEqual({ on: true, allowedTiers: [], allowedModels: [] })
  })

  it('round-trips delegation on/off, allowedTiers, and allowedModels cleanly', () => {
    const store: Record<string, string> = {}
    stub(store)
    writeComposerPrefs({
      ...DEFAULT_COMPOSER_PREFS,
      delegation: {
        on: false,
        allowedTiers: ['tier:low', 'High'],
        allowedModels: ['  gemini-4-hydrogen  ', '', 'claude-opus-5-5', 'gemini-4-hydrogen']
      }
    })
    expect(readComposerPrefs().delegation).toEqual({
      on: false,
      allowedTiers: ['Low', 'High'],
      allowedModels: ['gemini-4-hydrogen', 'claude-opus-5-5']
    })
  })
})

describe('smart route composer policy (t1736)', () => {
  afterEach(() => {
    delete (globalThis as { window?: unknown }).window
  })

  it('round-trips smart policy, hides effort picker, and files { modelPolicy: "smart" }', () => {
    const store: Record<string, string> = {}
    stub(store)
    writeComposerPrefs({
      ...DEFAULT_COMPOSER_PREFS,
      workerId: '',
      byWorker: { '': { model: '', effort: 'high', policy: 'smart' } }
    })
    const back = readComposerPrefs()
    expect(modelChoiceFor(back, '').policy).toBe('smart')
    expect(showsEffortPicker('', 'smart')).toBe(false)
    expect(
      filedModelChoice({
        model: '',
        modelPolicy: 'smart',
        modelTags: ['High'],
        effort: 'high',
        efforts: ['low', 'medium', 'high']
      })
    ).toEqual({ modelPolicy: 'smart' })
  })
})
