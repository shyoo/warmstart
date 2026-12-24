import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { Attachment } from '@shared/tasks.js'
import { execFileSync } from 'node:child_process'
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, dirname, join, resolve } from 'node:path'
import { adapter, adapters } from './adapters/index.js'
import { addGitConfig } from './adapters/openai-compatible.js'
import {
  externalGitRoots,
  gitMetadataRoots,
  grantedWritableRoots,
  linkedWritableRoots,
  workspaceGrants
} from './adapters/grants.js'
import { costModel, loadCostModels } from './costmodel.js'
import { spawnEnv } from './which.js'
import { APPROVE_TOOL, MCP_SERVER_NAME } from './mcpconfig.js'

/**
 * The claim M5 exists to test: **adding an adapter does not require touching the scheduler.**
 *
 * ⛔ These are not "does the object have the right fields" tests. Each one asserts a *consequence* —
 * that a missing capability produces different behaviour somewhere the scheduler reads, without any
 * code anywhere asking which adapter it is looking at. If one of these fails, something has been
 * branched on that should have been a capability.
 */

loadCostModels()

const ALL = adapters()

/**
 * Put an empty file named after each adapter's CLI at the front of PATH.
 *
 * ⚠️ `plan()` resolves the command through `which()` before it builds an argv, so every argv
 * assertion below used to require the real CLI to be installed — and passed on the author's machine
 * for exactly that reason. CI has none installed, which is how this was found: three of these threw
 * `'agy' is not on PATH`, and the API-key test quietly `continue`d past all three adapters and
 * asserted nothing at all. That last one is the worse failure, because it was green.
 *
 * ⛔ A stub proves nothing about the CLI and is not meant to. These tests are about the **argv
 * agentyard builds** — the flag that does not exist on `codex exec`, the input format that needs its
 * output format, the vendor key that must be stripped — and every one of those is a property of this
 * repository's code, provable on a machine that has never installed anything. Whether the binary
 * itself behaves as measured is a different question, asked by `npm run test:daemon`, which skips
 * visibly when the CLI is absent rather than pretending.
 *
 * The files are never executed. `which()` only needs a regular file, plus the executable bit off
 * Windows and a PATHEXT-matching extension on it, so both names are written.
 */
let stubDir: string | null = null
const realPath = process.env.PATH

beforeAll(() => {
  stubDir = mkdtempSync(join(tmpdir(), 'agentyard-stub-cli-'))
  for (const a of ALL) {
    for (const name of [a.info.command, `${a.info.command}.exe`]) {
      const file = join(stubDir, name)
      writeFileSync(file, '')
      chmodSync(file, 0o755)
    }
  }
  process.env.PATH = `${stubDir}${delimiter}${realPath ?? ''}`
})

afterAll(() => {
  if (realPath === undefined) delete process.env.PATH
  else process.env.PATH = realPath
  if (stubDir) rmSync(stubDir, { recursive: true, force: true })
})

describe('the registry', () => {
  it('carries five adapters, and each declares a distinct cost model', () => {
    expect(ALL.map((a) => a.info.id).sort()).toEqual([
      'antigravity-cli',
      'claude-code',
      'local-llm',
      'muse-code',
      'openai-compatible'
    ])
    const models = ALL.map((a) => a.info.policy.costModelId)
    expect(new Set(models).size).toBe(models.length)
  })

  it('every declared cost model actually loads', () => {
    // ⛔ A cost model referenced but absent is a scheduler that throws on its first tick with that
    // worker. The files are compiled in rather than read from disk precisely so this cannot happen
    // at packaging time, and this is what proves it.
    for (const a of ALL) {
      expect(() => costModel(a.info.policy.costModelId), a.info.id).not.toThrow()
    }
  })

  it('every adapter states how its capabilities were established', () => {
    for (const a of ALL) {
      expect(['measured', 'documented'], a.info.id).toContain(a.info.verification.level)
      expect(a.info.verification.asOf, a.info.id).toMatch(/^\d{4}-\d{2}-\d{2}$/)
      expect(a.info.verification.note.length, a.info.id).toBeGreaterThan(30)
    }
  })
})

describe('capability consequences, not capability fields', () => {
  it('an adapter without manual compaction declares a handoff wrap-up', () => {
    // Plan §9: "Antigravity having no /compact is not a special case - it makes moves 4 and 5 of the
    // cache clock unavailable, and preemption falls back to handoff. That is the whole change."
    for (const a of ALL) {
      if (!a.info.capabilities.manualCompact) {
        expect(a.info.policy.wrapUpProtocol, a.info.id).toBe('handoff')
      }
    }
  })

  /**
   * ⛔ **The gate that lets a reviewer stand in the operator's own trunk.** A quality review runs in
   * the project root — not a pooled worktree — because a landed task's branch is gone and a review
   * has to be able to read the code around the change. The one thing that makes standing there
   * acceptable is that the CLI is in a mode that cannot write, and `null` is a real answer: an
   * adapter with no such mode is never offered a review rather than being run in one that can edit.
   */
  it('every adapter names a read-only mode it actually has, or admits it has none', () => {
    for (const a of ALL) {
      const mode = a.info.capabilities.readOnlyPermissionMode
      if (mode === null) continue
      expect(a.info.capabilities.permissionModes, a.info.id).toContain(mode)
    }
  })

  it('declares no read-only mode when it has no permission modes at all', () => {
    for (const a of ALL) {
      if (a.info.capabilities.permissionModes.length === 0) {
        expect(a.info.capabilities.readOnlyPermissionMode, a.info.id).toBeNull()
      }
    }
  })

  it('an adapter with no classifier defaults to a safe unattended mode', () => {
    // ⛔ No fake auto modes. Codex sandboxes to workspace-write; Antigravity skips TUI prompts for
    // headless execution in pooled worktrees governed by mandate and landing checks.
    expect(adapter('openai-compatible').info.policy.defaultPermissionMode).toBe('workspace-write')
    expect(adapter('antigravity-cli').info.policy.defaultPermissionMode).toBe('dangerously-skip-permissions')
  })

  it('a settings-rules adapter can actually write rules, and a callback adapter does not', () => {
    for (const a of ALL) {
      if (a.info.capabilities.approvalChannel === 'settings_rules') {
        // ⛔ Declaring the channel without implementing it would mean every scheduled run on that
        // adapter is refused mid-flight with nobody to ask.
        expect(typeof a.writePermissions, a.info.id).toBe('function')
      } else {
        expect(a.writePermissions, a.info.id).toBeUndefined()
      }
    }
  })

  it('an adapter that cannot mint a session id can discover its transcript instead', () => {
    for (const a of ALL) {
      if (a.info.capabilities.mintsSessionId) {
        expect(a.transcriptPath('/root', '/cwd', 'abc'), a.info.id).toBeTruthy()
      } else {
        // Null, and a discovery function - otherwise the session is never metered at all.
        expect(a.transcriptPath('/root', '/cwd', 'abc'), a.info.id).toBeNull()
        expect(typeof a.discoverTranscript, a.info.id).toBe('function')
      }
    }
  })

  it('an adapter with no credential isolation is capped at one account', () => {
    // ⛔ The discovery that made maxAccounts a capability. Two workers on a keyring-backed CLI are
    // not two accounts; they are two rows sharing one window, each believing it has its own.
    for (const a of ALL) {
      if (a.info.id === 'local-llm') {
        expect(a.info.capabilities.maxAccounts).toBeNull()
      } else if (a.info.isolationEnvVar === null) {
        expect(a.info.capabilities.maxAccounts, a.info.id).toBe(1)
      } else {
        expect(a.info.capabilities.maxAccounts, a.info.id).toBeNull()
      }
    }
  })

  it('every adapter says where its token counts come from', () => {
    // ⛔ `none` would mean runs report as costing nothing rather than unknown. Nothing declares it
    // today; if something ever does, this is where the consequence has to be thought about again.
    for (const a of ALL) {
      expect(['transcript', 'stream', 'none'], a.info.id).toContain(a.info.capabilities.metering)
      if (a.info.capabilities.metering === 'stream') {
        // Metered from the stream means the decoder is the meter. No decoder, no numbers.
        expect(typeof a.decodeStream, a.info.id).toBe('function')
      }
    }
  })

  it('no adapter claims a quota probe it has not got', () => {
    // Every one of these reports `unknown` rather than a number, which the scheduler already handles
    // by marking the run quotaUnverified. Claiming `cli` without a free probe is what would hurt.
    for (const a of ALL) {
      expect(['cli', 'api', 'none'], a.info.id).toContain(a.info.capabilities.quotaProbe)
    }
  })

  it('stream-capable adapters declare the correct prompt wire format', () => {
    const agy = adapter('antigravity-cli')
    expect(agy.encodeStreamPrompt).toBeDefined()
    const agyEncoded = JSON.parse(agy.encodeStreamPrompt!('test prompt')) as {
      event: string
      message: { content: Array<{ text: string }> }
    }
    expect(agyEncoded.event).toBe('user')
    expect(agyEncoded.message.content[0]?.text).toBe('test prompt')

    const claude = adapter('claude-code')
    expect(claude.encodeStreamPrompt).toBeDefined()
    const claudeEncoded = JSON.parse(claude.encodeStreamPrompt!('test prompt')) as {
      type: string
      message: { content: Array<{ text: string }> }
    }
    expect(claudeEncoded.type).toBe('user')
    expect(claudeEncoded.message.content[0]?.text).toBe('test prompt')
  })
})

describe('a model the vendor stopped listing', () => {
  it('stays priced and accepted by name but is no longer offered', () => {
    // `agy models`: Gemini removals on 1.3.5 (2026-10-14), Claude 4.6 on 1.4.5 (2026-10-24).
    const agy = costModel('google.antigravity.2026-08')
    for (const id of [
      'gemini-3.1-pro', 'gemini-3.7-flash', 'gemini-3.6-flash', 'gemini-3.5-flash',
      'claude-sonnet-4-6', 'claude-opus-4-6-thinking'
    ]) {
      expect(agy.modelIds()).toContain(id)
      expect(agy.offeredModelIds()).not.toContain(id)
    }
    expect(agy.offeredModelIds()).toContain('gemini-3.8-flash')
  })

  it('offers exactly the model/effort pairs listed by agy 1.5.7 on 2026-11-12', () => {
    const agy = costModel('google.antigravity.2026-08')
    expect(agy.offeredModelIds().sort()).toEqual([
      'claude-opus-5-5', 'claude-sonnet-5-5', 'gemini-3.8-flash', 'gemini-4-argon', 'gemini-4-hydrogen', 'gpt-oss-120b'
    ])
    for (const id of agy.offeredModelIds()) {
      expect(agy.modelSpec(id)?.effort_levels).toEqual(
        id === 'gpt-oss-120b'
          ? ['medium']
          : id === 'gemini-4-hydrogen'
            ? ['low', 'medium', 'high', 'xhigh']
            : ['low', 'medium', 'high']
      )
    }
    for (const id of ['gemini-4-argon', 'gemini-4-hydrogen', 'claude-sonnet-5-5', 'claude-opus-5-5']) {
      expect(agy.modelSpec(id)?.context_window).toBeNull()
      expect(agy.modelSpec(id)?.input_per_mtok).toBeNull()
    }
    for (const id of Object.values(adapter('antigravity-cli').info.policy.defaultModels ?? {})) {
      expect(agy.offeredModelIds()).toContain(id)
    }
    expect(adapter('antigravity-cli').info.policy.defaultModel).toBe('gemini-4-hydrogen')
    expect(adapter('antigravity-cli').info.policy.defaultEffort).toBe('high')
  })
})

describe('a cost model may say it does not know', () => {
  it('offers the Codex CLI models verified in its refreshed model cache', () => {
    // Measured 2026-09-03 and 2026-09-20 from codex-cli's `$CODEX_HOME/models_cache.json`:
    // Astra and Sol are `visibility: list` (unlike gpt-reserve and codex-auto-review) and accept all six levels.
    // The cache is the CLI's own account-aware model catalogue, so it proves a Codex subscription
    // may select them; the public API catalogue alone would not establish that.
    const codex = costModel('openai.codex.2026-08')
    // gpt-6.3-astra, gpt-6.2-astra, gpt-6.2-sol: codex-cli 0.180.0's catalogue, 2026-12-24 (priority 1-3, max_context_window 872000).
    expect(codex.modelIds()).toContain('gpt-6.3-astra')
    expect(codex.modelSpec('gpt-6.3-astra')?.context_window).toBe(872000)
    expect(codex.modelSpec('gpt-6.3-astra')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra',
      'persistent'
    ])
    expect(codex.modelIds()).toContain('gpt-6.2-astra')
    expect(codex.modelSpec('gpt-6.2-astra')?.context_window).toBe(872000)
    expect(codex.modelSpec('gpt-6.2-astra')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra'
    ])
    expect(codex.modelIds()).toContain('gpt-6.2-sol')
    expect(codex.modelSpec('gpt-6.2-sol')?.context_window).toBe(872000)
    expect(codex.modelSpec('gpt-6.2-sol')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra'
    ])
    // gpt-6.1-sol: codex-cli 0.162.1's catalogue, 2026-10-10 (priority 1, low through ultra, 872000).
    expect(codex.modelIds()).toContain('gpt-6.1-sol')
    expect(codex.modelSpec('gpt-6.1-sol')?.effort_levels).toEqual(codex.modelSpec('gpt-6-sol')?.effort_levels)
    expect(codex.modelSpec('gpt-6.1-sol')?.effort_levels).toContain('ultra')
    expect(codex.modelSpec('gpt-6.1-sol')?.context_window).toBe(872000)
    // gpt-6.1-terra: the same CLI's catalogue, 2026-10-28 (t1276; priority 3, low through ultra, 872000).
    expect(codex.modelIds()).toContain('gpt-6.1-terra')
    expect(codex.modelSpec('gpt-6.1-terra')?.effort_levels).toEqual(codex.modelSpec('gpt-6.1-sol')?.effort_levels)
    expect(codex.modelSpec('gpt-6.1-terra')?.context_window).toBe(872000)
    expect(codex.modelIds()).toContain('gpt-6-astra')
    expect(codex.modelSpec('gpt-6-astra')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra'
    ])
    expect(codex.modelSpec('gpt-6-astra')?.context_window).toBe(1050000)
    expect(codex.modelIds()).toContain('gpt-6-sol')
    expect(codex.modelSpec('gpt-6-sol')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra'
    ])
    expect(codex.modelSpec('gpt-6-sol')?.context_window).toBe(1050000)
    expect(codex.modelIds()).toContain('gpt-5.6-sol')
    expect(codex.modelSpec('gpt-5.6-sol')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max',
      'ultra'
    ])

    const claude = costModel('anthropic.subscription.2026-08')
    expect(claude.modelIds()).toContain('claude-opus-5-5')
    expect(claude.modelSpec('claude-opus-5-5')?.effort_levels).toEqual([
      'low',
      'medium',
      'high',
      'xhigh',
      'max'
    ])
    expect(claude.modelSpec('claude-opus-5-5')?.context_window).toBe(1000000)
    expect(claude.modelIds()).toContain('claude-sonnet-5-5')
    expect(claude.modelSpec('claude-sonnet-5-5')?.effort_levels).toEqual(['low', 'medium', 'high', 'xhigh', 'max'])
    expect(claude.modelSpec('claude-sonnet-5-5')?.context_window).toBe(1000000)
    expect(claude.modelIds()).toContain('claude-haiku-5-5')
    expect(claude.modelSpec('claude-haiku-5-5')?.effort_levels).toEqual(['low', 'medium', 'high', 'xhigh', 'max'])
    expect(claude.modelSpec('claude-haiku-5-5')?.context_window).toBe(1000000)
    expect(claude.modelSpec('claude-haiku-5-5')?.input_per_mtok).toBe(0.1)
    expect(claude.modelSpec('claude-haiku-5-5')?.output_per_mtok).toBe(0.5)
    // The older Haiku still takes no effort at all.
    expect(claude.modelSpec('claude-haiku-4-5')?.effort_levels).toEqual([])
  })

  it('anthropic and openai price a steerable cache; google does not', () => {
    // ⭐ Codex moved from `unpriced` to priced on 2026-09-02, and the two remaining `false`s are not
    // the same kind of gap. Google bills context caching as storage per token-hour, which is a
    // different formula this repo has no number for. OpenAI turned out to sell the *same* lever
    // Anthropic does — 0.1x reads, 1.25x writes, a TTL that reuse refreshes — only at 30 minutes
    // instead of 60. The old `false` here rested on "no client-controlled TTL", which the vendor's
    // own prompt-caching guide contradicts.
    expect(costModel('anthropic.subscription.2026-08').canPriceCache()).toBe(true)
    expect(costModel('openai.codex.2026-08').canPriceCache()).toBe(true)
    expect(costModel('google.antigravity.2026-08').canPriceCache()).toBe(false)
  })

  it('codex prices a thirty-minute prefix, and prices it from the request', () => {
    // ⛔ Half of Anthropic's hour, and the halving is the point: every window derived from a TTL has
    // to come out of the file rather than out of a constant somebody wrote when there was one
    // provider. Source: OpenAI *Prompt caching*, read 2026-09-02 — "remains eligible for reuse for
    // 30 minutes after its most recent write or reuse".
    const codex = costModel('openai.codex.2026-08')
    expect(codex.cacheTtlMs()).toBe(30 * 60 * 1000)
    expect(costModel('anthropic.subscription.2026-08').cacheTtlMs()).toBe(60 * 60 * 1000)

    // ⚠️ From the request that wrote it, not from the response that ended it. A four-minute turn has
    // already spent four of the thirty; measuring from the response would report a prefix as warm
    // for four minutes after it had gone.
    const startedAt = 1_000_000
    expect(codex.cacheExpiryFor({ contextTokens: 50_000, lastRequestStartedAt: startedAt })).toBe(
      startedAt + 30 * 60 * 1000
    )
  })

  it('codex can be priced for a keepalive and still never compacted', () => {
    // ⛔ The two questions are independent and codex answers them differently. Its cache is now
    // priceable, so a read costs 0.1·C and can be reasoned about; but `codex exec` is one-shot with
    // no way to drive compaction from a headless run, so `costOfCompact` must stay null. A cost
    // model that priced a compaction here would have the clock offer a move the adapter refuses.
    const codex = costModel('openai.codex.2026-08')
    const session = { contextTokens: 100_000, model: 'gpt-5.6-luna' }
    expect(codex.costOfKeepalive(session)).toBeCloseTo(10_000, 0)
    expect(codex.costOfColdStart(100_000)).toBeCloseTo(125_000, 0)
    expect(codex.costOfCompact(session)).toBeNull()
  })

  it('an unpriced cache returns null rather than zero', () => {
    // ⛔ The distinction the whole `unpriced` state exists for. Zero would read as "a keepalive is
    // free", and the clock would do it forever.
    const google = costModel('google.antigravity.2026-08')
    const session = { contextTokens: 120_000, model: 'gemini-3.1-pro-high' }
    expect(google.costOfKeepalive(session)).toBeNull()
    expect(google.costOfCompact(session)).toBeNull()
    expect(google.costOfColdStart(120_000)).toBeNull()
  })

  it('an unpriced cache has no expiry to reason about', () => {
    // Zero would read as "already lapsed" and have the clock act on it.
    const google = costModel('google.antigravity.2026-08')
    expect(google.cacheExpiryFor({ contextTokens: 1000, lastRequestStartedAt: Date.now() })).toBeNull()
  })

  /**
   * ⛔ A **retention window is not a price**, and that is why `ttls[].write_multiplier` is nullable.
   * Codex was declared `ttls: []` to express "no lever a client can pull", which also erased the
   * clock — so every codex session drew a blank countdown and routing scored each one as holding no
   * cache at all. The window came back first, priced at nothing; `openai.codex.2026-08` has since
   * been given real multipliers, so the *nullable* half of the contract now lives in `costmodel.ts`
   * rather than in any bundled model. What is asserted here is the half that made routing wrong.
   */
  describe('the window a prefix is counted down against', () => {
    it('gives codex an expiry to count down, measured from the request start', () => {
      const codex = costModel('openai.codex.2026-08')
      const started = 1_800_000_000_000
      expect(codex.cacheTtlMs()).toBe(30 * 60 * 1000)
      expect(codex.cacheExpiryFor({ contextTokens: 40_000, lastRequestStartedAt: started })).toBe(
        started + 30 * 60 * 1000
      )
    })

    it('leaves a provider that declares no window at all with no clock', () => {
      // ⚠️ Null, never zero: zero reads as "already lapsed" and would have the clock act on it.
      expect(costModel('google.antigravity.2026-08').cacheTtlMs()).toBeNull()
      expect(costModel('anthropic.subscription.2026-08').cacheTtlMs()).toBe(60 * 60 * 1000)
    })
  })

  it('anthropic still prices everything it did before', () => {
    const anthropic = costModel('anthropic.subscription.2026-08')
    const session = { contextTokens: 100_000, model: 'claude-opus-5' }
    expect(anthropic.costOfKeepalive(session)).toBeCloseTo(10_000, 0)
    expect(anthropic.costOfColdStart(100_000)).toBeCloseTo(200_000, 0)
    expect(anthropic.costOfCompact(session)).toBeGreaterThan(10_000)
  })

  it('cost models match adapter compaction availability while leaving unpriced caches null-costed', () => {
    // Belt and braces on purpose: the adapter governs whether compaction exists, the cost model
    // declares measured compaction geometry and whether cache cost itself can be priced.
    expect(costModel('google.antigravity.2026-08').canCompact()).toBe(true)
    expect(costModel('google.antigravity.2026-08').costOfCompact({ contextTokens: 120_000, model: 'gemini-4-hydrogen' })).toBeNull()
    expect(costModel('openai.codex.2026-08').canCompact()).toBe(false)
    expect(costModel('anthropic.subscription.2026-08').canCompact()).toBe(true)
  })

  it('every model an adapter can be routed to is one its cost model can price', () => {
    // ⛔ The rule triage already enforces for escalation, checked here across the whole fleet: a model
    // agentyard cannot price is one it cannot gate, estimate for, or reason about the context of.
    for (const a of ALL) {
      const model = costModel(a.info.policy.costModelId)
      // A cost model either lists its models or declares the shape of the ones a server will name
      // (`dynamic_models`, local-llm) - never neither, which would leave nothing routable.
      const dynamic = model.dynamicModelPrefix()
      expect(model.modelIds().length > 0 || dynamic !== null, a.info.id).toBe(true)
      if (dynamic) {
        expect(model.modelSpec(`${dynamic}anything.gguf`)?.id, a.info.id).toBe(`${dynamic}anything.gguf`)
        expect(model.modelSpec(dynamic), 'the bare prefix names nothing').toBeNull()
        expect(model.modelSpec('anything.gguf'), 'a name outside the namespace is refused').toBeNull()
      }
    }
  })
})

describe('the measured surprises, kept as regressions', () => {
  it('codex exec is never given the interactive-only approval flag', () => {
    // ⛔ Measured 2026-08-25 against codex-cli 0.149.1: `--ask-for-approval` exists on `codex` and
    // NOT on `codex exec`. Written from the documentation, this adapter passed it on every scheduled
    // spawn - and every one of those spawns would have died on an argument error.
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    expect(plan.args).not.toContain('--ask-for-approval')
    expect(plan.args).toContain('exec')
    expect(plan.args).toContain('--json')
    // The sandbox is the only boundary left once there is no approval callback, so it must be set
    // and must not be the one that removes it.
    expect(plan.args).toContain('--sandbox')
    expect(plan.args).not.toContain('danger-full-access')
    expect(plan.args).not.toContain('--dangerously-bypass-approvals-and-sandbox')
  })

  it('agy is told which workspace it is in, not merely started inside it', () => {
    // ⭐ The flag whose absence let an agent commit to the trunk. Measured 2026-08-28: t17 was
    // spawned with `cwd` set to its pooled worktree and its conversation store recorded 45 distinct
    // absolute paths under `C:\Dev\multi_agent_controller` and zero under any workspace. The
    // process cwd is a starting position; `--add-dir` is what tells this CLI what its workspace is.
    const plan = adapter('antigravity-cli').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    const at = plan.args.indexOf('--add-dir')
    expect(at).toBeGreaterThan(-1)
    expect(plan.args[at + 1]).toBe('C:/tmp/work')
  })

  it('and is told again when resuming, which is the case that was actually broken', () => {
    // ⛔ The half that matters. A fresh launch was never the failure - the CLI has no opinion yet.
    // A conversation resumed by id arrives already pointed at wherever it was born, because Agy's
    // state outlives the process in `~/.gemini/antigravity/`. An adapter that bound the workspace
    // only on a cold start would fix the case that was never broken and leave this one exactly as
    // it was.
    const plan = adapter('antigravity-cli').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream',
      resumeFrom: 'conv-123'
    })
    const at = plan.args.indexOf('--add-dir')
    expect(at).toBeGreaterThan(-1)
    expect(plan.args[at + 1]).toBe('C:/tmp/work')
    // ⚠️ Both, not either. The point is the pairing: this run continues *that* conversation *here*.
    expect(plan.args).toContain('--conversation')
    expect(plan.args).toContain('conv-123')
  })

  it('agy is never given an input format without the output format it requires', () => {
    // Measured: `--input-format stream-json` requires `--output-format stream-json`. One without the
    // other is an argument error.
    const plan = adapter('antigravity-cli').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    const input = plan.args.indexOf('--input-format')
    const output = plan.args.indexOf('--output-format')
    expect(input).toBeGreaterThan(-1)
    expect(output).toBeGreaterThan(-1)
    expect(plan.args[input + 1]).toBe('stream-json')
    expect(plan.args[output + 1]).toBe('stream-json')
  })

  it('agy is never given a bare -p, because -p takes the prompt as its value there', () => {
    // ⛔ The bug that made this adapter fail 100% of its dispatches, measured 2026-08-27 on agy
    // 1.1.21. `-p` / `--print` / `--prompt` are one *string* flag on agy, not a boolean, so a bare
    // `-p` swallowed the next token. The CLI says so itself:
    //
    //   Error: -p took "--input-format" as its prompt, so the intended prompt was left as an
    //   argument and ignored.
    //
    // ⚠️ Exit 2 in **zero seconds**, which is exactly what this install's only Antigravity work
    // session had recorded: `outcome=failed`, `in=0 out=0`, and a note blaming the agent for
    // ending "without reporting completion" on an account that was signed in the whole time.
    //
    // The prompt is not passed here at all - with `--input-format stream-json` the CLI reads NDJSON
    // from stdin - so print mode is switched on with an empty value and nothing else.
    const plan = adapter('antigravity-cli').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    expect(plan.args).not.toContain('-p')
    expect(plan.args).not.toContain('--print')
    expect(plan.args).not.toContain('--prompt')
    // ⛔ One token, `--print=`. Not `['-p', '']`: an empty-string argv entry has to survive
    // node-pty, the `cmd /d /c` shim path and Windows quoting to arrive still empty, and this is
    // precisely the kind of thing that works on one path and vanishes on another.
    expect(plan.args).toContain('--print=')
    const print = plan.args.indexOf('--print=')
    expect(plan.args[print + 1]).toBe('--input-format')
  })

  it('agy passes dangerously-skip-permissions and print-timeout so headless work is not aborted', () => {
    const plan = adapter('antigravity-cli').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    expect(plan.args).toContain('--dangerously-skip-permissions')
    expect(plan.args).toContain('--print-timeout')
    expect(plan.args[plan.args.indexOf('--print-timeout') + 1]).toBe('24h')
  })

  it('agy plans one-shot --print=/compact against --conversation without --input-format stream-json', () => {
    const ad = adapter('antigravity-cli')
    expect(ad.info.capabilities.manualCompact).toBe(true)
    expect(ad.info.capabilities.compactTransport).toBe('print')
    expect(ad.info.policy.wrapUpProtocol).toBe('handoff')

    const plan = ad.plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream',
      resumeFrom: '22d89a02-0e80-44f2-8469-5f8bc2fb3d7b',
      compact: true
    })
    expect(plan.args).toContain('--conversation')
    expect(plan.args).toContain('22d89a02-0e80-44f2-8469-5f8bc2fb3d7b')
    expect(plan.args).toContain('--print=/compact')
    expect(plan.args).toContain('--output-format')
    expect(plan.args).not.toContain('--input-format')
    expect(plan.args).not.toContain('--print=')
  })

  it('agy refuses a compact plan without a conversation id to resume', () => {
    expect(() =>
      adapter('antigravity-cli').plan({
        sessionId: 'ignored',
        isolationRoot: 'C:/tmp/root',
        cwd: 'C:/tmp/work',
        transport: 'stream',
        compact: true
      })
    ).toThrow(/conversation/i)
  })

  it('no adapter leaks a vendor API key into a commissioned session', () => {
    // ⛔ A key in the environment silently outranks the subscription the worker was commissioned
    // with and bills a different account. Checked for all three because it is the failure nobody
    // notices until the invoice.
    const keys = [
      'ANTHROPIC_API_KEY',
      'CLAUDE_CODE_OAUTH_TOKEN',
      'GEMINI_API_KEY',
      'GOOGLE_API_KEY',
      'OPENAI_API_KEY',
      'CODEX_API_KEY'
    ]
    const saved = { ...process.env }
    try {
      for (const k of keys) process.env[k] = 'leaked'
      for (const a of ALL) {
        // ⛔ No try/catch. This used to swallow a throw from `plan()` and `continue`, which on any
        // machine without the CLIs meant the test checked nothing and still reported green - the
        // exact shape of coverage draining away unnoticed. The PATH stub above removes the reason
        // it was there.
        const plan = a.plan({
          sessionId: 'ignored',
          // Muse creates its XDG and prompt directories while planning. A Windows-shaped relative
          // path such as `C:/tmp/root` is therefore a repository-relative path off Windows and used
          // to leave a literal `C:` directory in every macOS/Linux checkout that ran this test.
          isolationRoot: join(stubDir!, 'worker-root'),
          cwd: 'C:/tmp/work',
          transport: 'stream'
        })
        for (const k of keys) {
          if (plan.env[k] === 'leaked') {
            // Only the vendor's own keys must be stripped, not every key in existence.
            const owns =
              (a.info.id === 'claude-code' && k.startsWith('ANTHROPIC')) ||
              (a.info.id === 'claude-code' && k.startsWith('CLAUDE')) ||
              (a.info.id === 'antigravity-cli' && (k.startsWith('GEMINI') || k.startsWith('GOOGLE'))) ||
              (a.info.id === 'openai-compatible' && (k.startsWith('OPENAI') || k.startsWith('CODEX')))
            expect(owns, `${a.info.id} leaked ${k}`).toBe(false)
          }
        }
      }
    } finally {
      for (const k of keys) {
        if (saved[k] === undefined) delete process.env[k]
        else process.env[k] = saved[k]
      }
    }
  })

  it('plans every adapter without creating a Windows drive name in the checkout', () => {
    const leakedDrive = join(process.cwd(), 'C:')
    // A checkout that ran the pre-fix suite still holds the empty tree it left (git never sees an
    // empty directory), and against that the assertion below cannot tell old leak from new. Say so
    // rather than fail as if plan() had just recreated it.
    expect(
      existsSync(leakedDrive),
      `${leakedDrive} exists before planning - a stale leak from an earlier run; delete it and rerun`
    ).toBe(false)
    expect(() => {
      for (const a of ALL) {
        a.plan({
          sessionId: 'ignored',
          isolationRoot: join(stubDir!, 'worker-root'),
          cwd: 'C:/tmp/work',
          transport: 'stream'
        })
      }
    }).not.toThrow()
    expect(() => realpathSync(leakedDrive)).toThrow()
  })
})

/**
 * The one string in this repository that is written out twice and must agree in both places.
 *
 * ⛔ `--permission-prompt-tool` is given `mcp__<server>__approve`, where `<server>` is the key the
 * daemon registers the MCP server under. The server itself declares that name in a separate bundle
 * (`src/mcp/index.ts`), spawned as its own process and deliberately sharing no daemon module - so a
 * type error cannot connect them. Renaming the project moved one and not the other, and the failure
 * mode is silent: the CLI asks a tool that does not exist and every approval hangs or denies.
 */
describe('a stream transport has two halves, and only one of them was wired', () => {
  /**
   * ⛔ The rule this whole block exists for. `decodeStream` is documented as required for any
   * adapter offering `stream`, and it was enforced by the fact that a missing decoder produces
   * visibly nothing. The *input* half had no such rule and no such symptom: `sendPrompt` fell
   * through to Claude Code's `{"type":"user",...}` envelope for any adapter that declared no
   * encoder, so codex received a prompt beginning with the literal text `{"type":"user"` and
   * nobody could tell, because it never got as far as reading it.
   */
  it('every adapter offering the stream transport can encode a prompt for it', () => {
    for (const ad of ALL) {
      if (!ad.info.capabilities.transports.includes('stream')) continue
      expect(
        ad.encodeStreamPrompt,
        `${ad.info.id} offers the stream transport with no encodeStreamPrompt; ` +
          "sendPrompt would silently send it another vendor's envelope"
      ).toBeTypeOf('function')
      expect(ad.decodeStream, `${ad.info.id} offers the stream transport with no decoder`).toBeTypeOf(
        'function'
      )
    }
  })

  it('codex takes its prompt as raw text, because stdin *is* the prompt', () => {
    // ⛔ Measured 2026-08-29, codex-cli 0.151.0. `codex exec --help`: "If not provided as an argument
    // (or if `-` is used), instructions are read from stdin." There is no envelope to speak - JSON
    // on stdin is not a protocol frame, it is a prompt that happens to look like JSON.
    const encode = adapter('openai-compatible').encodeStreamPrompt
    expect(encode).toBeTypeOf('function')
    expect(encode?.('fix the thing')).toBe('fix the thing')
    expect(encode?.('fix the thing')).not.toContain('"type"')
  })

  it('codex declares that its stdin takes one prompt and then must close', () => {
    // ⛔ The half that actually hung t52. Measured 2026-08-29: `codex exec` prints
    // `Reading prompt from stdin...` and blocks until EOF. Left open, the process sat for 50
    // minutes on 62ms of CPU - running, by every signal the daemon had, and never asked anything.
    expect(adapter('openai-compatible').info.capabilities.streamPrompts).toBe('once')
  })

  it('the CLIs that hold a conversation on stdin say so, and are not lumped in', () => {
    // ⚠️ The point of the field is that it discriminates. If every adapter answered the same way it
    // would be a constant, and the next one-shot CLI would hang exactly as codex did.
    expect(adapter('claude-code').info.capabilities.streamPrompts).toBe('conversation')
    expect(adapter('antigravity-cli').info.capabilities.streamPrompts).toBe('conversation')
    const answers = new Set(ALL.map((a) => a.info.capabilities.streamPrompts))
    expect(answers.size).toBeGreaterThan(1)
  })

  it('uses Claude Code’s control frame to interrupt an active stream turn before a queued compaction', () => {
    // ⛔ t623 proved that `/compact` as an ordinary user message waits behind the active turn. The
    // interrupt must be a control frame, not an ESC (which corrupts JSONL stdin) or another prompt.
    const encode = adapter('claude-code').encodeStreamInterrupt
    expect(encode).toBeTypeOf('function')
    expect(JSON.parse(encode?.('preempt-t623') ?? '{}')).toEqual({
      type: 'control_request',
      request_id: 'preempt-t623',
      request: { subtype: 'interrupt' }
    })
    expect(adapter('antigravity-cli').encodeStreamInterrupt).toBeUndefined()
    expect(adapter('openai-compatible').encodeStreamInterrupt).toBeUndefined()
    expect(adapter('claude-code').isStreamInterruptResult?.('aborted_tools')).toBe(true)
    expect(adapter('claude-code').isStreamInterruptResult?.('aborted_streaming')).toBe(true)
    expect(adapter('claude-code').isStreamInterruptResult?.('api_error')).toBe(false)
  })

  it('a successful codex turn produces a terminal record, not only a usage record', () => {
    // ⛔ `turn.completed` is both the only usage record and the last record `codex exec` writes.
    // Returning usage alone left a successful run with no terminal event: nothing completed the
    // task, and the process exit was then read as "ended without reporting completion" - a run that
    // did the work and was marked as having failed to finish. Measured 2026-08-29, codex-cli 0.151.0.
    const decode = adapter('openai-compatible').decodeStream
    expect(decode).toBeTypeOf('function')
    const out = decode?.({
      type: 'turn.completed',
      usage: {
        input_tokens: 13015,
        cached_input_tokens: 11008,
        cache_write_input_tokens: 0,
        output_tokens: 5,
        reasoning_output_tokens: 0
      }
    })
    const events = Array.isArray(out) ? out : out ? [out] : []
    // Usage first: a caller that stopped at the terminal record would never learn what it cost.
    expect(events.map((e) => e.kind)).toEqual(['usage', 'result'])
    const result = events[1]
    expect(result?.kind === 'result' && result.isError).toBe(false)
  })

  it('a codex turn the account was refused is a result that says isError, carrying the refusal', () => {
    // ⛔ The record behind two whole classes of mis-filed quality review. Verbatim from this
    // install's rollout on 2026-09-09: codex reports a model the ChatGPT plan may not use as a
    // *turn*, with the vendor's 400 envelope as its text. `isError` is the only thing separating
    // this from an answer — `reviewer.ts`'s `ask` ignored it and let `extractJson` parse the
    // envelope as the reviewer's verdict, which then failed on a missing `rubric_version`.
    const decode = adapter('openai-compatible').decodeStream
    const out = decode?.({
      type: 'turn.failed',
      error: {
        message:
          '{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The ' +
          "'gpt-5.4-mini' model is not supported when using Codex with a ChatGPT account.\"}}",
        codex_error_info: 'other'
      }
    })
    const events = Array.isArray(out) ? out : out ? [out] : []
    // ⛔ No usage record on a failed turn: nothing was spent, and pairing one here would meter it.
    expect(events.map((e) => e.kind)).toEqual(['result'])
    const result = events[0]
    expect(result?.kind === 'result' && result.isError).toBe(true)
    expect(result?.kind === 'result' && result.text).toContain('not supported when using Codex')
  })

  it('codex supports per-session MCP registration via CLI config overrides', () => {
    // ⭐ Codex supports MCP via -c mcp_servers.<name>... per-session overrides,
    // so capabilities.mcp is true.
    expect(adapter('openai-compatible').info.capabilities.mcp).toBe(true)
  })

  it('a one-shot CLI resumes by respawning, and never by a second prompt', () => {
    // ⛔ **This assertion was `resumeSession === false` until 2026-09-02, and it conflated two
    // different things.** Its stated reason was that `codex exec` exits after its turn, "so there is
    // no conversation left to reuse". The *process* is gone; the *conversation* is not. Codex writes
    // a rollout file under `$CODEX_HOME` and `codex exec resume <thread_id>` reads it back —
    // measured against codex-cli 0.151.0, which answers a bad id with `no rollout found for thread
    // id <uuid>` rather than with "resume is not a thing".
    //
    // The half of that reasoning which is real — a prompt delivered into a pipe that closed when the
    // first one went out, the 50-minute hang measured on t52 — is about continuing a **live**
    // session, and it is enforced where it belongs: `warmSessionFor` returns null for any
    // `streamPrompts: 'once'` adapter whatever its state says. `resumeSession` governs a *respawn*
    // carrying prior context, which is one prompt into one fresh process: exactly what one-shot
    // means.
    const once = ALL.filter((a) => a.info.capabilities.streamPrompts === 'once')
    expect(once.length).toBeGreaterThan(0)
    for (const ad of once) {
      // ⛔ The pairing that can actually fail. A one-shot adapter must not claim `manualCompact`:
      // a `/compact` would consume the one prompt stdin has room for and the task's own
      // instructions would never arrive. `compactOnResume` says exactly this in as many words and
      // relies on nobody declaring both; this is what keeps that true.
      // ⚠️ Deliberately not `expect(streamPrompts).toBe('once')` inside a list already filtered to
      // `'once'` — an assertion that cannot fail reads as cover and provides none.
      expect(
        ad.info.capabilities.manualCompact,
        `${ad.info.id} takes one prompt per session, so a compaction would eat the task's own`
      ).toBe(false)
    }
  })

  it('codex resume is the argv that was actually measured, in the order that parses', () => {
    // ⛔ Every flag here is positional in the clap sense, and the order is not cosmetic. Measured
    // 2026-09-02 against codex-cli 0.151.0: `--sandbox`, `--cd` and `--add-dir` are declared on
    // `exec` and **not** on the `resume` subcommand, so they must precede the word `resume` or the
    // process dies on an argument error. The trailing `-` is the PROMPT argument and means "read it
    // from stdin"; without it resume prints `No prompt provided via stdin` and exits **0** having
    // done nothing at all, which no caller would notice.
    const thread = '0199e5b1-6d2e-7a51-9c3f-1b2c3d4e5f60'
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ours-not-codexs',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream',
      resumeFrom: thread
    })
    const at = (flag: string) => plan.args.indexOf(flag)
    expect(at('resume')).toBeGreaterThan(-1)
    expect(at('--sandbox')).toBeLessThan(at('resume'))
    expect(at('--cd')).toBeLessThan(at('resume'))
    expect(at('--skip-git-repo-check')).toBeLessThan(at('resume'))
    // The thread id, then the stdin marker, and nothing after them.
    expect(plan.args.slice(-2)).toEqual([thread, '-'])
    // ⛔ Codex's id, never ours. `sessionId` is this fleet's row key and codex has never heard of it.
    expect(plan.args).not.toContain('ours-not-codexs')
  })

  it('a codex spawn with nothing to resume is exactly the argv it always was', () => {
    // ⚠️ The regression guard on the common path: adding resume must not put a stray subcommand or a
    // stdin marker on an ordinary cold start.
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    expect(plan.args).not.toContain('resume')
    expect(plan.args).not.toContain('-')
  })

  it('a pty codex session ignores resumeFrom rather than mangling the TUI argv', () => {
    // ⛔ `exec resume` is the headless path. The interactive TUI takes its conversation back a
    // different way, and handing it `exec` would replace the terminal the operator asked for.
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'pty',
      resumeFrom: '0199e5b1-6d2e-7a51-9c3f-1b2c3d4e5f60'
    })
    expect(plan.args).not.toContain('resume')
    expect(plan.args).not.toContain('exec')
  })

  /**
   * ⛔ **t493, 2026-09-16: codex could not fetch, push or run `gh`, and it was the sandbox, not the
   * tools.** `workspace-write` ships with outbound network off and `exec` has no prompt to ask for it,
   * so every call died at the socket (*"forbidden by its access permissions"*) and the agent stopped
   * to ask how a branch could be pushed. The finishing instruction tells every worktree agent to
   * *fetch first*, so this was failing on every codex run. Measured on codex-cli 0.151.0: the `-c`
   * below flips the rollout's `sandbox_policy.network_access` to `true` and `git ls-remote` answers.
   */
  it('a headless codex run is allowed the network, on exec and ahead of resume', () => {
    const spawn = (resumeFrom?: string) =>
      adapter('openai-compatible').plan({
        sessionId: 'ignored',
        isolationRoot: 'C:/tmp/root',
        cwd: 'C:/tmp/work',
        transport: 'stream',
        resumeFrom
      })
    const key = 'sandbox_workspace_write.network_access=true'
    const cold = spawn()
    expect(cold.args[cold.args.indexOf(key) - 1]).toBe('-c')
    // ⛔ `-c` is declared on `exec`; after the `resume` subcommand it would be an argument error.
    const warm = spawn('0199e5b1-6d2e-7a51-9c3f-1b2c3d4e5f60')
    expect(warm.args.indexOf(key)).toBeGreaterThan(-1)
    expect(warm.args.indexOf(key)).toBeLessThan(warm.args.indexOf('resume'))
    // ⚠️ The key names one sandbox mode. A read-only run stays exactly as read-only as it was.
    const ro = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream',
      permissionMode: 'read-only'
    })
    expect(ro.args).not.toContain(key)
  })

  /**
   * ⛔ The second half of t493. With the network open, git on Windows still failed inside the
   * sandbox — *"schannel: AcquireCredentialsHandle failed: SEC_E_NO_CREDENTIALS"*, the restricted
   * token cannot open the user's certificate store — and `-c http.sslBackend=openssl` answered.
   * It travels as `GIT_CONFIG_*` because `GIT_SSL_BACKEND` is not a variable git reads, and codex
   * appends its own `safe.directory` entries after whatever count it inherits (measured).
   */
  it('git inside the codex sandbox is told to use the OpenSSL backend, on Windows', () => {
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: 'C:/tmp/work',
      transport: 'stream'
    })
    const env = plan.env ?? {}
    const pairs = Array.from({ length: Number(env.GIT_CONFIG_COUNT ?? 0) }, (_, i) => [
      env[`GIT_CONFIG_KEY_${i}`],
      env[`GIT_CONFIG_VALUE_${i}`]
    ])
    if (process.platform === 'win32') expect(pairs).toContainEqual(['http.sslBackend', 'openssl'])
    else expect(pairs).not.toContainEqual(['http.sslBackend', 'openssl'])
  })

  it('a git config entry is appended after the ones the shell already carries', () => {
    // ⚠️ An operator whose shell sets `GIT_CONFIG_COUNT` for its own reasons must not lose entry 0.
    const env: Record<string, string> = {
      GIT_CONFIG_COUNT: '1',
      GIT_CONFIG_KEY_0: 'user.name',
      GIT_CONFIG_VALUE_0: 'operator'
    }
    addGitConfig(env, 'http.sslBackend', 'openssl')
    expect(env).toEqual({
      GIT_CONFIG_COUNT: '2',
      GIT_CONFIG_KEY_0: 'user.name',
      GIT_CONFIG_VALUE_0: 'operator',
      GIT_CONFIG_KEY_1: 'http.sslBackend',
      GIT_CONFIG_VALUE_1: 'openssl'
    })
    // And a count that is not a number is treated as none, not as a crash or a negative index.
    const odd: Record<string, string> = { GIT_CONFIG_COUNT: 'many' }
    addGitConfig(odd, 'a.b', 'c')
    expect(odd).toEqual({ GIT_CONFIG_COUNT: '1', GIT_CONFIG_KEY_0: 'a.b', GIT_CONFIG_VALUE_0: 'c' })
  })
})

describe('the MCP server is called the same thing at both ends', () => {
  it('the approve tool names the server the config registers', () => {
    expect(APPROVE_TOOL).toBe(`mcp__${MCP_SERVER_NAME}__approve`)
  })

  it('claude-code is told to call exactly that tool', () => {
    const claude = ALL.find((a) => a.info.id === 'claude-code')
    expect(claude).toBeDefined()
    // ⛔ An empty directory, never `tmpdir()` itself. `plan()` walks its `cwd`'s entries looking for
    // links that leave the workspace (`linkedWritableRoots`), and the temp directory on a machine
    // that runs this suite holds every fixture a crashed test left behind — 28,760 entries on
    // 2026-09-16, 1.6s idle and past the 15s budget under a full-suite run (t494's landing).
    const cwd = mkdtempSync(join(tmpdir(), 'agentyard-adapters-cwd-'))
    try {
      const plan = claude?.plan({
        sessionId: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
        isolationRoot: join(tmpdir(), 'mac-adapters-test'),
        cwd,
        transport: 'stream',
        mcpConfig: join(tmpdir(), 'mcp.json')
      })
      const i = plan?.args.indexOf('--permission-prompt-tool') ?? -1
      expect(i, 'claude-code no longer passes --permission-prompt-tool').toBeGreaterThan(-1)
      expect(plan?.args[i + 1]).toBe(APPROVE_TOOL)
    } finally {
      rmSync(cwd, { recursive: true, force: true })
    }
  })

  it('openai-compatible translates mcpConfig into per-session -c overrides', () => {
    const codex = ALL.find((a) => a.info.id === 'openai-compatible')
    expect(codex).toBeDefined()
    const dir = mkdtempSync(join(tmpdir(), 'codex-mcp-test-'))
    const cwd = mkdtempSync(join(tmpdir(), 'codex-mcp-cwd-'))
    const mcpConfigFile = join(dir, 'mcp.json')
    writeFileSync(
      mcpConfigFile,
      JSON.stringify({
        mcpServers: {
          [MCP_SERVER_NAME]: {
            command: 'node',
            args: ['out/main/agentyard-mcp.js'],
            env: {
              WARMSTART_SESSION_ID: 'test-codex-session',
              WARMSTART_TIER: 'worker'
            }
          }
        }
      })
    )
    try {
      const plan = codex?.plan({
        sessionId: 'test-codex-session',
        isolationRoot: dir,
        cwd,
        transport: 'stream',
        mcpConfig: mcpConfigFile
      })
      expect(plan?.args).toContain('-c')
      expect(plan?.args).toContain(`mcp_servers.${MCP_SERVER_NAME}.command="node"`)
      expect(plan?.args).toContain(`mcp_servers.${MCP_SERVER_NAME}.args=["out/main/agentyard-mcp.js"]`)
      expect(plan?.args).toContain(`mcp_servers.${MCP_SERVER_NAME}.env.WARMSTART_SESSION_ID="test-codex-session"`)
      expect(plan?.args).toContain(`mcp_servers.${MCP_SERVER_NAME}.default_tools_approval_mode="approve"`)
    } finally {
      rmSync(dir, { recursive: true, force: true })
      rmSync(cwd, { recursive: true, force: true })
    }
  })

  it('the standalone MCP bundle declares that same name', () => {
    // ⚠️ Read from source rather than imported: importing it would start a server on stdio.
    const src = readFileSync(join(import.meta.dirname, '..', 'mcp', 'index.ts'), 'utf8')
    const declared = /new McpServer\(\{\s*name:\s*'([^']+)'/.exec(src)?.[1]
    expect(declared, 'could not find the McpServer name in src/mcp/index.ts').toBeDefined()
    expect(declared).toBe(MCP_SERVER_NAME)
  })
})

/**
 * How an account gets signed in, as data.
 *
 * ⚠️ The renderer used to decide this with `id === 'claude-code' ? ['auth','login'] : ['login']` —
 * a branch on an adapter name, which this design forbids, and which was wrong the first time it met
 * a CLI that has no login subcommand. Commissioning an Antigravity account failed with *unexpected
 * argument "login"* (agy 1.1.20, 2026-08-26).
 */
describe('login', () => {
  it('every adapter declares how its accounts are signed in', () => {
    for (const a of ALL) {
      expect(['cli', 'external'], a.info.id).toContain(a.info.login.kind)
    }
  })

  it('a CLI login always has an argv — an empty one would open a billable session', () => {
    for (const a of ALL) {
      if (a.info.login.kind !== 'cli') continue
      expect(a.info.login.argv.length, a.info.id).toBeGreaterThan(0)
    }
  })

  it('an adapter whose credential is not in a directory declares no CLI login', () => {
    // ⛔ The real coupling: no isolation env var means the credential lives somewhere this app does
    // not manage — the OS keyring for Antigravity — and there is nothing for a terminal pane to run.
    for (const a of ALL) {
      if (a.info.isolationEnvVar !== null) continue
      if (a.info.capabilities.maxAccounts !== 1) continue
      expect(a.info.login.kind, `${a.info.id} claims a CLI login it cannot have`).toBe('external')
    }
  })

  it('says where the credential comes from when there is no CLI login', () => {
    for (const a of ALL) {
      if (a.info.login.kind !== 'external') continue
      // A reason nobody can act on is the same as no reason.
      expect(a.info.login.reason.length, a.info.id).toBeGreaterThan(40)
    }
  })
})

/**
 * Refreshing a usage cache without spending a turn.
 *
 * ⭐ Measured 2026-08-27: `/usage` typed into an interactive claude session rewrites
 * `cachedUsageUtilization` and costs nothing, where `-p /usage` spends a turn and answers in prose.
 * The difference is print mode versus the client, and the project believed the wrong half of it for
 * three months. See docs/cost-model.md §5.
 */
describe('usageRefresh', () => {
  it('is declared per adapter rather than inferred from a name', () => {
    for (const a of ALL) {
      const r = a.info.usageRefresh
      expect(r === null || typeof r === 'object', a.info.id).toBe(true)
    }
  })

  it('never declares an empty command — that would send a bare carriage return into a TUI', () => {
    for (const a of ALL) {
      if (!a.info.usageRefresh) continue
      expect(a.info.usageRefresh.command.trim().length, a.info.id).toBeGreaterThan(0)
    }
  })

  it('waits for the TUI before typing, and for the answer before reading', () => {
    // ⛔ Being early is the failure that looks like success: the file is read before the CLI has
    // rewritten it, so the *old* number comes back and is stamped with a fresh age.
    for (const a of ALL) {
      const r = a.info.usageRefresh
      if (!r) continue
      expect(r.readyMs, `${a.info.id} readyMs`).toBeGreaterThanOrEqual(5_000)
      expect(r.settleMs, `${a.info.id} settleMs`).toBeGreaterThanOrEqual(5_000)
    }
  })

  it('only an adapter that can be metered at all gets one', () => {
    // A refresh writes a percentage; a percentage is only useful next to tokens we measured
    // ourselves. An adapter we cannot meter would be pairing a real number with a guess.
    //
    // ⚠️ This said `transcript` until 2026-08-27, which was the right *reason* attached to too
    // narrow a test. `stream` metering is also measurement — Antigravity emits per-turn usage in
    // its own stream records, and `transcript.ts` bills from them exactly — it is simply only
    // available while this app is attached to the process, rather than reconstructable from a file
    // afterwards. The state the reason actually excludes is `none`: a declarative adapter, whose
    // runs cost an unknown amount, must not pair that unknown with a real percentage.
    for (const a of ALL) {
      if (!a.info.usageRefresh) continue
      expect(a.info.capabilities.metering, a.info.id).not.toBe('none')
    }
  })
})

/**
 * Signed in is not the same as set up.
 *
 * ⛔ Measured 2026-08-27: `claude auth login` writes `oauthAccount` and `userID` into an isolation
 * root but not `hasCompletedOnboarding`, so the first interactive session there opens the theme
 * picker and the login-method chooser. `-p` skips all of it, which is why a worker can run
 * scheduled work for days and still be unable to answer `/usage`.
 */
describe('firstRun', () => {
  it('an adapter that can refresh usage must say how its first-run screens get answered', () => {
    // ⛔ The coupling that this cost a day to learn: driving a slash command needs a TUI, and a TUI
    // that has never been set up shows onboarding instead of a prompt. Declaring one without the
    // other builds a probe that silently returns the same stale number forever.
    for (const a of ALL) {
      if (!a.info.usageRefresh) continue
      expect(a.info.firstRun, `${a.info.id} drives a TUI but declares no first-run`).not.toBeNull()
    }
  })

  it('names the config key that proves the screens were answered', () => {
    for (const a of ALL) {
      if (!a.info.firstRun) continue
      expect(a.info.firstRun.completedKey.length, a.info.id).toBeGreaterThan(0)
    }
  })

  it('explains itself to whoever has to click through it', () => {
    for (const a of ALL) {
      if (!a.info.firstRun) continue
      expect(a.info.firstRun.reason.length, a.info.id).toBeGreaterThan(40)
    }
  })
})

/**
 * Pre-answering the folder-trust dialog.
 *
 * ⛔ Measured 2026-08-27: an unanswered trust dialog swallows every keystroke sent to a session, so
 * the usage probe was typing `/usage` into it and pressing Enter on "Yes, I trust this folder" —
 * reporting "no fresher reading" every time, for weeks of wall-clock if nobody had looked.
 */
describe('trustDirectory', () => {
  it('merges into the vendor config instead of replacing it', () => {
    const a = ALL.find((x) => x.info.id === 'claude-code')
    if (!a?.trustDirectory) return

    const root = mkdtempSync(join(tmpdir(), 'agentyard-trust-'))
    const file = join(root, '.claude.json')
    // Everything here is the vendor's or the operator's, and none of it is ours to lose.
    writeFileSync(
      file,
      JSON.stringify({
        oauthAccount: { account: 'someone' },
        hasCompletedOnboarding: true,
        projects: { 'C:/Dev/theirs': { hasTrustDialogAccepted: true, other: 1 } }
      })
    )

    a.trustDirectory(root, join(root, 'scratch'))
    const after = JSON.parse(readFileSync(file, 'utf8')) as {
      oauthAccount: unknown
      hasCompletedOnboarding: unknown
      projects: Record<string, Record<string, unknown>>
    }

    expect(after.oauthAccount, 'the credential survived').toEqual({ account: 'someone' })
    expect(after.hasCompletedOnboarding).toBe(true)
    expect(after.projects['C:/Dev/theirs']).toEqual({ hasTrustDialogAccepted: true, other: 1 })
    const key = join(root, 'scratch').replace(/\\/g, '/')
    expect(after.projects[key]?.hasTrustDialogAccepted).toBe(true)

    rmSync(root, { recursive: true, force: true })
  })

  it('leaves a config it cannot parse alone', () => {
    const a = ALL.find((x) => x.info.id === 'claude-code')
    if (!a?.trustDirectory) return

    const root = mkdtempSync(join(tmpdir(), 'agentyard-trust-'))
    const file = join(root, '.claude.json')
    writeFileSync(file, '{ this is not json')
    a.trustDirectory(root, join(root, 'scratch'))
    // ⛔ Overwriting an unparseable config would destroy a credential nothing here can reconstruct.
    expect(readFileSync(file, 'utf8')).toBe('{ this is not json')
    rmSync(root, { recursive: true, force: true })
  })

  it('pre-configures sandbox and trusts directory for codex', () => {
    const a = ALL.find((x) => x.info.id === 'openai-compatible')
    if (!a?.trustDirectory) return

    const root = mkdtempSync(join(tmpdir(), 'agentyard-trust-'))
    const file = join(root, 'config.toml')
    const dir = join(root, 'scratch')

    a.trustDirectory(root, dir)
    const content = readFileSync(file, 'utf8')
    expect(content).toContain('[windows]')
    expect(content).toContain('sandbox = "elevated"')
    expect(content).toContain(`[projects.'${dir}']`)
    expect(content).toContain('trust_level = "trusted"')

    rmSync(root, { recursive: true, force: true })
  })
})

describe('probeQuota', () => {
  it('claude-code labels windows as Claude 5h / Claude 7d and orders 5h above 7d', async () => {
    const a = adapter('claude-code')
    const root = mkdtempSync(join(tmpdir(), 'agentyard-claude-quota-'))
    const file = join(root, '.claude.json')
    writeFileSync(
      file,
      JSON.stringify({
        cachedUsageUtilization: {
          fetchedAtMs: 1_700_000_000_000,
          utilization: {
            limits: [
              { kind: 'weekly', group: 'weekly', percent: 20, resets_at: '2026-09-03T00:00:00Z' },
              { kind: 'session', group: 'session', percent: 30, resets_at: '2026-08-30T05:30:00Z' }
            ]
          }
        }
      })
    )

    const res = await a.probeQuota(root)
    expect(res.windows.map((w) => w.label)).toEqual(['Claude 5h', 'Claude 7d'])
    expect(res.windows.map((w) => w.id)).toEqual(['session', 'weekly'])
    expect(res.windows[0]!.percent).toBe(30)
    expect(res.windows[1]!.percent).toBe(20)

    rmSync(root, { recursive: true, force: true })
  })
})

describe('probeIdentity', () => {
  it('antigravity-cli probes identity and returns valid structure', async () => {
    const a = adapter('antigravity-cli')
    const probe = await a.probeIdentity('/ignored')
    expect(typeof probe).toBe('object')
    expect(probe.loggedIn === null || typeof probe.loggedIn === 'boolean').toBe(true)
    if (probe.loggedIn) {
      expect(typeof probe.account).toBe('string')
      expect(probe.account).toContain('@')
      expect(probe.subscriptionType).toBe('Google AI Pro')
    }
  })
})

/**
 * What a spawned agent CLI inherits.
 *
 * ⛔ Measured 2026-08-30: a Claude Code session's environment carries around twenty `CLAUDE*`
 * variables — `CLAUDE_CODE_HOST_SESSION_ID`, `CLAUDE_CODE_MESSAGING_SOCKET`,
 * `CLAUDE_CODE_MESSAGING_TOKEN`, `CLAUDE_CODE_BRIDGE_SESSION_ID`, `CLAUDECODE=1` — and every adapter
 * built its environment by copying `process.env` wholesale. A daemon started from inside such a
 * session handed each worker the operator's own session handle and messaging socket, on an account
 * it was not commissioned with. An isolation root that inherits the host's identity is not isolated.
 */
describe('the environment a worker inherits', () => {
  const HOST = {
    CLAUDECODE: '1',
    CLAUDE_CODE_HOST_SESSION_ID: 'the-operators-session',
    CLAUDE_CODE_MESSAGING_TOKEN: 'a-secret',
    CLAUDE_CODE_ENTRYPOINT: 'claude-desktop',
    CLAUDE_CONFIG_DIR: 'C:/Users/operator/.claude',
    CLAUDE_AGENT_SDK_VERSION: '9.9.9',
    ANTHROPIC_API_KEY: 'sk-should-not-travel'
  }

  const withHostEnv = <T,>(run: () => T): T => {
    const saved: Record<string, string | undefined> = {}
    for (const [k, v] of Object.entries(HOST)) {
      saved[k] = process.env[k]
      process.env[k] = v
    }
    try {
      return run()
    } finally {
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k]
        else process.env[k] = v
      }
    }
  }

  it('carries none of the host session across', () => {
    const env = withHostEnv(() => spawnEnv())
    for (const key of Object.keys(HOST)) {
      expect(env[key], `${key} must not reach a worker`).toBeUndefined()
    }
  })

  it('still carries the operating system, because a spawn needs it', () => {
    // ⛔ The reason this is a deny by prefix and not a whitelist of what to keep. A whitelist has to
    // enumerate everything a CLI needs on three platforms, and one omission is a spawn that fails
    // in a way nobody can trace — which is exactly how a hand-set PATH broke a probe on 2026-08-30.
    const env = withHostEnv(() => spawnEnv())
    expect(Object.keys(env).length).toBeGreaterThan(5)
    // ⚠️ Looked up case-insensitively, because `process.env` on Windows is a case-insensitive
    // proxy while a plain object is not: `Object.keys` yields `SYSTEMROOT` and `process.env.SystemRoot`
    // still reads. Harmless for a spawn - the OS is case-insensitive when the child reads it back -
    // but it makes an exact-key assertion here a test of Windows trivia rather than of this function.
    const find = (name: string): string | undefined =>
      Object.entries(env).find(([k]) => k.toLowerCase() === name.toLowerCase())?.[1]
    const os = process.platform === 'win32' ? 'SystemRoot' : 'HOME'
    if (process.env[os]) expect(find(os)).toBe(process.env[os])
  })

  it('and a variable the vendor adds later is denied before anybody hears of it', () => {
    const saved = process.env.CLAUDE_CODE_SOMETHING_INVENTED_TOMORROW
    process.env.CLAUDE_CODE_SOMETHING_INVENTED_TOMORROW = 'x'
    try {
      expect(spawnEnv().CLAUDE_CODE_SOMETHING_INVENTED_TOMORROW).toBeUndefined()
    } finally {
      if (saved === undefined) delete process.env.CLAUDE_CODE_SOMETHING_INVENTED_TOMORROW
      else process.env.CLAUDE_CODE_SOMETHING_INVENTED_TOMORROW = saved
    }
  })

  it('every adapter that spawns a CLI goes through it', () => {
    // ⚠️ The drift guard. Each adapter built its own environment by hand, and all three had the same
    // hole; a fourth written from the pattern of the first would have had it too.
    for (const id of ['claude-code', 'antigravity-cli', 'openai-compatible', 'local-llm']) {
      const plan = withHostEnv(() =>
        adapter(id).plan({
          sessionId: '00000000-0000-4000-8000-000000000000',
          isolationRoot: 'http://127.0.0.1:8080',
          transport: 'stream',
          cwd: 'C:/anywhere'
        } as never)
      )
      for (const key of Object.keys(HOST)) {
        // ⚠️ Except the one each adapter sets for itself, which must be the *worker's* root and never
        // the inherited value.
        if (key === 'CLAUDE_CONFIG_DIR' && id === 'claude-code') {
          expect(plan.env?.CLAUDE_CONFIG_DIR).toBe('http://127.0.0.1:8080')
          continue
        }
        expect(plan.env?.[key], `${id} leaks ${key}`).toBeUndefined()
      }
    }
  })
})

describe('local-llm adapter', () => {
  const ad = adapter('local-llm')

  it('declares conservative capabilities appropriate for local inference', () => {
    const c = ad.info.capabilities
    expect(c.transports).toEqual(['stream'])
    expect(c.permissionModes).toEqual(['default', 'read-only'])
    expect(c.readOnlyPermissionMode).toBe('read-only')
    expect(c.classifierBackedAuto).toBe(false)
    expect(c.approvalChannel).toBe('none')
    expect(c.manualCompact).toBe(false)
    expect(c.resumeSession).toBe(false)
    expect(c.mcp).toBe(false)
    expect(c.quotaProbe).toBe('none')
    expect(c.streamPrompts).toBe('conversation')
    expect(c.metering).toBe('stream')
    expect(c.maxAccounts).toBeNull()
  })

  it('encodes stream prompts as Antigravity-style JSON', () => {
    const encoded = ad.encodeStreamPrompt?.('hello local model')
    expect(encoded).toBeDefined()
    const parsed = JSON.parse(encoded!) as { event: string; message: { content: Array<{ text: string }> } }
    expect(parsed.event).toBe('user')
    expect(parsed.message.content[0]?.text).toBe('hello local model')
  })

  it('decodes stream records from the bridge correctly', () => {
    const decode = ad.decodeStream!
    expect(decode).toBeTypeOf('function')

    // init record
    expect(decode({ type: 'init', model: 'qwen3-coder', session_id: 's1' })).toEqual({
      kind: 'init',
      sessionId: 's1',
      model: 'qwen3-coder',
      permissionMode: null
    })

    // assistant text
    expect(decode({ type: 'assistant_text', text: 'working on it...' })).toEqual({
      kind: 'assistant_text',
      text: 'working on it...'
    })

    // usage record
    expect(
      decode({
        type: 'usage',
        usage: { input_tokens: 150, output_tokens: 42, cache_read_tokens: 0, cache_write_tokens: 0 },
        final: true
      })
    ).toEqual({
      kind: 'usage',
      usage: { input: 150, output: 42, thinking: 0, cacheRead: 0, cacheWrite: 0 },
      final: true
    })

    // result record
    expect(decode({ type: 'result', text: 'All done', status: 'SUCCESS' })).toEqual({
      kind: 'result',
      text: 'All done',
      costUsd: null,
      isError: false,
      terminalReason: 'SUCCESS'
    })

    // task_complete tool result
    expect(
      decode({ type: 'tool_result', tool: 'task_complete', summary: 'Implemented feature X' })
    ).toEqual({
      kind: 'result',
      text: 'Implemented feature X',
      costUsd: null,
      isError: false,
      terminalReason: 'task_complete'
    })
  })

  it('plan configures endpoint URL and model in environment', () => {
    const plan = ad.plan({
      sessionId: 'sess-123',
      isolationRoot: 'http://127.0.0.1:9090',
      cwd: 'C:/test',
      transport: 'stream',
      model: 'local-llm:qwen3-coder-30b-a3b'
    })

    expect(plan.env.LOCAL_LLM_ENDPOINT).toBe('http://127.0.0.1:9090')
    // As stored: the bridge strips the namespace before the server sees it.
    expect(plan.env.LOCAL_LLM_MODEL).toBe('local-llm:qwen3-coder-30b-a3b')
    expect(plan.env.LOCAL_LLM_SESSION_ID).toBe('sess-123')
  })
})

/**
 * ⛔ The fault that made every codex worktree commit impossible.
 *
 * Measured on t56, 2026-08-30, across three runs and ~1.8M tokens: *"Could not commit: sandbox
 * denies writes to `.git/worktrees/ws1/index.lock`, so sync/rebase and staging both failed."*
 * `--sandbox workspace-write` makes `cwd` writable and a worktree keeps none of its git metadata
 * there — `<worktree>/.git` is a *file* pointing into the trunk. The agent could edit and could
 * never commit, on every pooled worktree, for every task.
 *
 * ⚠️ Built against a **real** `git worktree add`, not a fixture. The whole fault is the difference
 * between what a worktree's `.git` is and what everyone assumes it is, and a hand-written fixture
 * would encode the assumption rather than test it.
 */
describe('a worker that has to be able to commit', () => {
  let trunk: string
  let work: string
  let made = false

  beforeAll(() => {
    trunk = mkdtempSync(join(tmpdir(), 'agentyard-worktree-trunk-'))
    work = join(mkdtempSync(join(tmpdir(), 'agentyard-worktree-ws-')), 'ws1')
    const git = (args: string[], cwd: string): void => {
      execFileSync('git', args, { cwd, stdio: 'pipe' })
    }
    // ⛔ No try/catch. git is not optional here: this repo's entire workspace model is
    // `git worktree`, so a machine without it cannot run the thing under test at all — and a
    // swallowed failure would leave these four tests passing while asserting nothing, which is
    // precisely the `stall.test.ts` fault fixed earlier today.
    git(['init', '-q', '-b', 'main'], trunk)
    git(['config', 'user.email', 'test@example.com'], trunk)
    git(['config', 'user.name', 'test'], trunk)
    writeFileSync(join(trunk, 'a.txt'), 'a\n')
    git(['add', '-A'], trunk)
    git(['commit', '-qm', 'first'], trunk)
    git(['worktree', 'add', '-q', '-b', 'topic', work], trunk)
    made = true
  })

  afterAll(() => {
    try {
      rmSync(trunk, { recursive: true, force: true })
      rmSync(join(work, '..'), { recursive: true, force: true })
    } catch {
      // Windows file locks
    }
  })

  it('is given every directory its commit writes to, none of which is its own', () => {
    expect(made, 'the worktree fixture must actually have been built').toBe(true)
    const roots = gitMetadataRoots(work)
    // ⛔ The three paths a commit on a worktree branch touches: the index in the slot directory, and
    //    the objects and the branch ref in the common `.git`. Asserted by *containment*, because
    //    which of the returned roots covers which path is an implementation detail and the
    //    requirement is only that each one is covered.
    const norm = (p: string): string => {
      try {
        return realpathSync.native(p).toLowerCase()
      } catch {
        return resolve(p).toLowerCase()
      }
    }
    const covered = (p: string): boolean =>
      roots.some((r: string) => norm(p).startsWith(norm(r)))
    const gitDir = resolve(work, /gitdir:\s*(.+)/.exec(readFileSync(join(work, '.git'), 'utf8'))![1]!.trim())
    expect(covered(join(gitDir, 'index.lock'))).toBe(true)
    expect(covered(join(trunk, '.git', 'objects'))).toBe(true)
    expect(covered(join(trunk, '.git', 'refs', 'heads', 'topic'))).toBe(true)
    // ⚠️ And `cwd` itself is not among them: `workspace-write` already grants it, and passing it
    //    again would say this function had found something it had not.
    expect(roots.map(norm)).not.toContain(norm(work))
  })

  /**
   * ⭐ **This asserted the opposite until t470, and the belief it encoded was measured false.**
   * *"In a normal checkout `.git` is a directory under `cwd`, the sandbox already covers it"* was
   * true of the sandbox as it was. Codex's elevated Windows backend grants each writable root a
   * write ACE and then writes an explicit **deny** ACE on that root's `.git` — its own audit log,
   * 2026-09-16: `granting write ACE to C:\Dev\warmstart-site` followed by `applied deny ACE to
   * protect C:\Dev\warmstart-site\.git`. So the one directory a commit must have is the one the
   * sandbox takes back, and naming it as a root in its own right is what stops that — probed
   * against codex-cli 0.151.0 the same day: two grant lines, no deny line, and the commit succeeds.
   */
  it('names an ordinary clone’s own .git, because a sandbox can carve it back out', () => {
    expect(made, 'the worktree fixture must actually have been built').toBe(true)
    expect(gitMetadataRoots(trunk)).toEqual([join(trunk, '.git')])
    // ⛔ And it is *not* in the `icacls` set. That reset exists for worktrees this fleet created
    //    under a sandbox; an ordinary clone's `.git` belongs to whoever owns the checkout, and
    //    rewriting the ACLs on somebody's own repository is not a thing a spawn may do.
    expect(externalGitRoots(trunk)).toEqual([])
    // ⚠️ The worktree case is unchanged: its metadata really is outside, so it is both granted and
    //    reset.
    expect(externalGitRoots(work)).toEqual(gitMetadataRoots(work))
  })

  it('says nothing about a directory that is not a repository at all', () => {
    // ⚠️ `--skip-git-repo-check` means a `vcs: none` project runs here too.
    const bare = mkdtempSync(join(tmpdir(), 'agentyard-worktree-none-'))
    try {
      expect(gitMetadataRoots(bare)).toEqual([])
      expect(externalGitRoots(bare)).toEqual([])
      // ⚠️ And a granted folder that is not a repository contributes only itself — which is what the
      //    attachment store is.
      expect(grantedWritableRoots([bare])).toEqual([bare])
    } finally {
      rmSync(bare, { recursive: true, force: true })
    }
  })

  /**
   * ⛔ **t469, 2026-09-15, and the shape of the failure is why this is pinned on every adapter that
   * takes the flag.** The operator attached `C:\Dev\warmstart-site` to the task; the grant reached
   * the argv on both runs (daemon log, 02:14:44 and 02:23:16); codex made every edit it was asked
   * for; and `git commit` there died on `fatal: Unable to create
   * 'C:/Dev/warmstart-site/.git/index.lock': Permission denied`. All of the work, none of it
   * recorded, and a question put to the operator that no click of theirs could answer.
   */
  it('grants an attached repository’s .git beside it, so the work can be committed', () => {
    expect(made, 'the worktree fixture must actually have been built').toBe(true)
    expect(grantedWritableRoots([trunk])).toEqual([trunk, join(trunk, '.git')])
    for (const adapterId of ['openai-compatible', 'claude-code', 'antigravity-cli'] as const) {
      const plan = adapter(adapterId).plan({
        sessionId: '5e551011-0000-4000-8000-000000000001',
        isolationRoot: 'C:/tmp/root',
        cwd: work,
        transport: 'stream',
        grantDirs: [trunk]
      })
      const granted = plan.args.filter((_, i) => plan.args[i - 1] === '--add-dir')
      expect(granted, adapterId).toContain(trunk)
      expect(granted, adapterId).toContain(join(trunk, '.git'))
    }
  })

  it('puts them on the codex argv, so the sandbox actually hears about them', () => {
    expect(made, 'the worktree fixture must actually have been built').toBe(true)
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: work,
      transport: 'stream'
    })
    for (const root of gitMetadataRoots(work)) {
      expect(plan.args[plan.args.indexOf(root) - 1]).toBe('--add-dir')
    }
    // ⛔ And the sandbox is still on. Widening the writable set is the fix; removing the boundary
    //    is the thing this must never quietly become.
    expect(plan.args).toContain('workspace-write')
    expect(plan.args).not.toContain('--dangerously-bypass-approvals-and-sandbox')
  })
})

/**
 * ⛔ The fault that made one pool member in three unable to run the suite at all.
 *
 * Measured on t171, 2026-09-03. `ws2/node_modules` on this install is a directory junction to the
 * trunk's, so that one worktree does not carry a second copy. The sandbox was told about the
 * workspace and the two git directories and nothing else, and `npm test` died before a single test
 * ran: `EPERM: operation not permitted, open …\ws2\node_modules\.vite-temp\vitest.config.ts…`.
 *
 * ⚠️ **The expensive part is that it looked like flakiness.** The same task, branch and commands
 * passed 1,576 / 1,642 / 1,644 tests in `ws1` and `ws3`, which have real directories there. An agent
 * cannot tell "this workspace is shaped differently" from "I broke the build", and this one
 * committed with the suite unverified rather than reporting a fault it had no way to name.
 *
 * ⛔ Built on a **real** `git worktree` with a **real** junction, for `gitWritableRoots`' reason: the
 * whole fault is the gap between what a workspace looks like and what it resolves to, and a fixture
 * made of plain directories would encode the assumption instead of testing it.
 */
describe('a workspace that shares a directory with the trunk', () => {
  let trunk: string
  let work: string
  let made = false

  const norm = (p: string): string => {
    try {
      return realpathSync.native(p).toLowerCase()
    } catch {
      return resolve(p).toLowerCase()
    }
  }

  beforeAll(() => {
    trunk = mkdtempSync(join(tmpdir(), 'agentyard-linked-trunk-'))
    work = join(mkdtempSync(join(tmpdir(), 'agentyard-linked-ws-')), 'ws1')
    const git = (args: string[], cwd: string): void => {
      execFileSync('git', args, { cwd, stdio: 'pipe' })
    }
    git(['init', '-q', '-b', 'main'], trunk)
    git(['config', 'user.email', 'test@example.com'], trunk)
    git(['config', 'user.name', 'test'], trunk)
    writeFileSync(join(trunk, 'a.txt'), 'a\n')
    git(['add', '-A'], trunk)
    git(['commit', '-qm', 'first'], trunk)
    mkdirSync(join(trunk, 'node_modules', 'vite'), { recursive: true })
    git(['worktree', 'add', '-q', '-b', 'topic', work], trunk)
    mkdirSync(join(work, 'src'))
    // ⛔ `'junction'`, not `'dir'`. A directory *symlink* on Windows needs a privilege no scheduled
    //    worker has, a junction needs none, and a junction is what this install actually holds.
    //    Node ignores the type off Windows and makes an ordinary symlink, which resolves the same.
    symlinkSync(join(trunk, 'node_modules'), join(work, 'node_modules'), 'junction')
    symlinkSync(join(work, 'src'), join(work, 'lib'), 'junction')
    made = true
  })

  afterAll(() => {
    try {
      rmSync(join(work, '..'), { recursive: true, force: true })
      rmSync(trunk, { recursive: true, force: true })
    } catch {
      // Windows file locks
    }
  })

  it('grants where a link leaves the workspace for, not where it appears to be', () => {
    expect(made, 'the junction fixture must actually have been built').toBe(true)
    expect(linkedWritableRoots(work).map(norm)).toEqual([norm(join(trunk, 'node_modules'))])
  })

  it('stays quiet about a link that lands back inside, and about ordinary directories', () => {
    expect(made, 'the junction fixture must actually have been built').toBe(true)
    // ⛔ The guard against widening by habit, the same one `gitWritableRoots` carries. `lib` is a
    //    link and `src` is a directory, and the sandbox already covers both because they are in
    //    `cwd`. ⚠️ `trunk` is the control: `node_modules` there is a real directory, and a
    //    workspace that shares nothing must ask for nothing.
    const roots = linkedWritableRoots(work).map(norm)
    expect(roots).not.toContain(norm(join(work, 'lib')))
    expect(roots).not.toContain(norm(join(work, 'src')))
    expect(linkedWritableRoots(trunk)).toEqual([])
  })

  it('hands an adapter one list covering the commit and the test run alike', () => {
    expect(made, 'the junction fixture must actually have been built').toBe(true)
    const grants = workspaceGrants(work).map(norm)
    const covered = (p: string): boolean => grants.some((r) => norm(p).startsWith(r))
    const gitDir = resolve(work, /gitdir:\s*(.+)/.exec(readFileSync(join(work, '.git'), 'utf8'))![1]!.trim())
    expect(covered(join(gitDir, 'index.lock'))).toBe(true)
    expect(covered(join(trunk, '.git', 'objects'))).toBe(true)
    // ⭐ The one t171 was missing, and the reason the two lists are asked for together.
    expect(covered(join(trunk, 'node_modules', 'vite'))).toBe(true)
  })

  it('names it on the codex argv, ahead of any resume, with the sandbox still on', () => {
    expect(made, 'the junction fixture must actually have been built').toBe(true)
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: work,
      transport: 'stream',
      resumeFrom: 'thread-1'
    })
    for (const root of linkedWritableRoots(work)) {
      expect(plan.args[plan.args.indexOf(root) - 1]).toBe('--add-dir')
      // ⛔ `--add-dir` is declared on `exec` and not on `resume`; after the subcommand it is an
      //    argument error rather than a grant.
      expect(plan.args.indexOf(root)).toBeLessThan(plan.args.indexOf('resume'))
    }
    expect(plan.args).toContain('workspace-write')
    expect(plan.args).not.toContain('--dangerously-bypass-approvals-and-sandbox')
  })

  it('gives Claude Code the same grants, and never the trunk it works beside', () => {
    expect(made, 'the junction fixture must actually have been built').toBe(true)
    const plan = adapter('claude-code').plan({
      sessionId: '5e551011-0000-4000-8000-000000000001',
      isolationRoot: 'C:/tmp/root',
      cwd: work,
      transport: 'stream'
    })
    for (const root of workspaceGrants(work)) {
      expect(plan.args[plan.args.indexOf(root) - 1]).toBe('--add-dir')
    }
    // ⛔ The whole difference between this and "allow the project directory". The trunk's checkout
    //    is the one place no agent may work (AGENTS.md), and nothing about a worktree's mechanics
    //    needs it — only its `.git` and whatever it links to.
    const granted = plan.args.filter((_, i) => plan.args[i - 1] === '--add-dir').map(norm)
    expect(granted).not.toContain(norm(trunk))
    expect(granted).toContain(norm(join(trunk, 'node_modules')))
  })
})

/**
 * How an image reaches an agent, and how it must not.
 *
 * ⛔ These are the reason `imageInput` is data rather than a boolean. Three CLIs give three answers
 * — measured 2026-08-31 against claude 2.1.251, agy 1.1.22 and codex 0.151.0 — and one of them is
 * not "ignores it".
 */
describe('an image, and the three channels it can travel down', () => {
  const png = Buffer.from(
    'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
    'base64'
  )
  let store: string | null = null
  let image: Attachment
  let folder: Attachment

  beforeAll(async () => {
    store = mkdtempSync(join(tmpdir(), 'agentyard-adapter-image-'))
    process.env.WARMSTART_DATA_DIR = store
    const db = await import('./db.js')
    const attachments = await import('./attachments.js')
    db.openDb(join(store, 'images.db'))
    image = attachments.createAttachment(png, 'image/png', { width: 1, height: 1 })
    const folderPath = join(store, 'operator-context')
    mkdirSync(folderPath)
    folder = attachments.createFolderAttachment(folderPath)
  })

  afterAll(async () => {
    const db = await import('./db.js')
    db.closeDb()
    delete process.env.WARMSTART_DATA_DIR
    if (store) rmSync(store, { recursive: true, force: true })
  })

  it('every adapter says how it takes one, and the answer is one of three', () => {
    for (const a of ALL) {
      expect(['inline', 'spawn-flag', 'none'], a.info.id).toContain(a.info.capabilities.imageInput)
    }
  })

  it('claude puts the bytes in its envelope, before the text', () => {
    const encode = adapter('claude-code').encodeStreamPrompt
    expect(encode).toBeTruthy()
    const payload = JSON.parse(encode!('look at this', [image])) as {
      type: string
      message: { content: { type: string; source?: { media_type: string; data: string } }[] }
    }
    expect(payload.type).toBe('user')
    const content = payload.message.content
    // ⛔ Order, not merely presence. A question asked before the picture arrives is a question
    // about nothing, and this is the order the 2026-08-31 measurement used.
    expect(content[0]?.type).toBe('image')
    expect(content[0]?.source?.media_type).toBe('image/png')
    expect(content[0]?.source?.data).toBe(png.toString('base64'))
    expect(content[1]?.type).toBe('text')
  })

  it('claude still sends a plain envelope when there is no image', () => {
    const encode = adapter('claude-code').encodeStreamPrompt
    const payload = JSON.parse(encode!('just words')) as {
      message: { content: { type: string }[] }
    }
    expect(payload.message.content.map((c) => c.type)).toEqual(['text'])
  })

  /**
   * ⛔ **The regression that matters.** agy does not drop an image block, it fails the whole turn on
   * one: `"status":"ERROR","num_turns":0,"error":"stream input content block type \"image\" is not
   * supported (only \"text\")"`, measured 2026-08-31. A run that died that way would be read as
   * the agent having failed the task.
   */
  it('antigravity is never handed an image block, even when one is offered', () => {
    const encode = adapter('antigravity-cli').encodeStreamPrompt
    const payload = encode!('look at this', [image])
    expect(payload).not.toContain('"image"')
    expect(payload).not.toContain('base64')
    expect(JSON.parse(payload)).toMatchObject({
      event: 'user',
      message: { role: 'user', content: [{ type: 'text', text: 'look at this' }] }
    })
  })

  it('and it says so as a capability, so nothing has to know its name', () => {
    expect(adapter('antigravity-cli').info.capabilities.imageInput).toBe('none')
  })

  it('codex takes its images at spawn, and is allowed to read them', () => {
    expect(adapter('openai-compatible').info.capabilities.imageInput).toBe('spawn-flag')
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: process.cwd(),
      transport: 'stream',
      attachments: [image]
    })
    expect(plan.args[plan.args.indexOf(image.file) - 1]).toBe('-i')
    // ⛔ And the sandbox is told about the directory. `workspace-write` does not reach the
    // attachment store, so without this codex is handed a path it is forbidden to open — which is
    // the one failure the file-path fallback exists to prevent.
    const dir = dirname(image.file)
    expect(plan.args[plan.args.indexOf(dir) - 1]).toBe('--add-dir')
  })

  it('grants a selected folder to each agent without treating it as an image', () => {
    for (const adapterId of ['claude-code', 'antigravity-cli', 'openai-compatible'] as const) {
      const plan = adapter(adapterId).plan({
        sessionId: 'ignored',
        isolationRoot: 'C:/tmp/root',
        cwd: process.cwd(),
        transport: 'stream',
        attachments: [folder]
      })
      expect(plan.args[plan.args.indexOf(folder.file) - 1], adapterId).toBe('--add-dir')
      expect(plan.args).not.toContain('-i')
    }
  })

  /**
   * ⭐ t461, 2026-09-15. A piece filed by a planner that held a folder grant came back having done
   * everything except the part the grant was for: *"separate-site changes were blocked by
   * filesystem permissions"*. The grant is resolved by `grantedDirsFor` and arrives here as
   * `grantDirs`; this is the argv half of it, on every adapter that sandboxes.
   */
  it('grants an inherited directory to each sandboxing agent', () => {
    const inherited = process.cwd()
    for (const adapterId of ['claude-code', 'antigravity-cli', 'openai-compatible'] as const) {
      const plan = adapter(adapterId).plan({
        sessionId: 'ignored',
        isolationRoot: 'C:/tmp/root',
        cwd: dirname(process.cwd()),
        transport: 'stream',
        grantDirs: [inherited]
      })
      expect(plan.args[plan.args.indexOf(inherited) - 1], adapterId).toBe('--add-dir')
    }
  })

  /**
   * ⛔ codex declares `--add-dir` on `exec` and **not** on `resume`, so a grant written after the
   * subcommand is an argument error rather than a grant — the same rule the git roots follow.
   */
  it('puts an inherited grant ahead of codex’s resume subcommand', () => {
    const inherited = process.cwd()
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: dirname(process.cwd()),
      transport: 'stream',
      resumeFrom: 'vendor-session-id',
      grantDirs: [inherited]
    })
    expect(plan.args.indexOf(inherited)).toBeLessThan(plan.args.indexOf('resume'))
  })

  /** ⚠️ One directory, one flag. A folder attached here and inherited from a parent is one grant. */
  it('names a directory once when it arrives by both routes', () => {
    const plan = adapter('claude-code').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: process.cwd(),
      transport: 'stream',
      attachments: [folder],
      grantDirs: [folder.file]
    })
    expect(plan.args.filter((a) => a === folder.file)).toHaveLength(1)
  })

  /**
   * ⛔ The gate one layer above the encoder, and the one that decides whether a turn survives. The
   * encoder tests above prove antigravity's envelope is clean if it is called; this proves it is
   * never offered the bytes in the first place, which is what keeps the rule a capability rather
   * than a promise each adapter has to keep on its own.
   */
  it('offers the bytes only to the adapter that says it can take them', async () => {
    const { inlineImagesFor } = await import('./sessions.js')
    expect(inlineImagesFor('claude-code', [image])).toHaveLength(1)
    expect(inlineImagesFor('antigravity-cli', [image])).toEqual([])
    // ⚠️ Also none for codex, for the opposite reason: they went into its argv at spawn, and a
    // second copy down a channel it does not have would be paid for twice if it worked at all.
    expect(inlineImagesFor('openai-compatible', [image])).toEqual([])
    expect(inlineImagesFor('local-llm', [image])).toEqual([])
  })

  it('and adds neither flag on a run that carries nothing', () => {
    const plan = adapter('openai-compatible').plan({
      sessionId: 'ignored',
      isolationRoot: 'C:/tmp/root',
      cwd: process.cwd(),
      transport: 'stream'
    })
    expect(plan.args).not.toContain('-i')
  })
})
