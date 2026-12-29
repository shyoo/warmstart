/**
 * Smart Route policy and per-task decision provenance types.
 *
 * Mirrors `crates/warmstart-core/src/smartroute.rs` so the renderer, settings RPC, daemon
 * scheduler, and controller agree on defaults, bounds, and serialized JSON shape.
 */

import { asTierTag } from './modeltags.js'

export type SmartRouteQuotaPolicy = 'rule-guided' | 'availability-first' | 'strict-capability'

export const SMART_ROUTE_QUOTA_POLICY_LABELS: Record<SmartRouteQuotaPolicy, string> = {
  'rule-guided': 'Rule-guided',
  'availability-first': 'Availability-first',
  'strict-capability': 'Strict capability'
}

export const SMART_ROUTE_QUOTA_POLICY_HINTS: Record<SmartRouteQuotaPolicy, string> = {
  'rule-guided':
    'Borderline tasks may step down toward spare tiers when preferred buckets are hot/exhausted; strict matches keep their tier and wait.',
  'availability-first':
    'Prefer stepping across or down to capable tiers with spare quota so work rarely waits on a busy bucket.',
  'strict-capability':
    'Choose purely by capability rules; quota balancing happens strictly inside the chosen tier.'
}

export const DEFAULT_SMART_ROUTE_HOURLY_CAP = 60
export const MIN_SMART_ROUTE_HOURLY_CAP = 1
export const MAX_SMART_ROUTE_HOURLY_CAP = 500

export const DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS = 45
export const MIN_SMART_ROUTE_TIMEOUT_SECONDS = 15
export const MAX_SMART_ROUTE_TIMEOUT_SECONDS = 180

export const DEFAULT_TIER_RULES: Record<string, string> = {
  High:
    'Complex architecture or system design, 3D model / visual-spatial work, hard root-cause debugging, or high-stakes reasoning.',
  Med:
    'Long-term moderate design work, multi-turn orchestration or conversations, planning, and coordination (delegating routine dev work to tier:low).',
  Low:
    'Most routine development work: feature implementation, bug fixes, tests, refactoring, documentation, and delegated dev subtasks.'
}

export const DEFAULT_SMART_ROUTE_GENERAL_RULES =
  "Pick the lowest tier that satisfies the task's capability requirements. For borderline tasks, prefer stepping down to a tier with spare quota when the preferred tier is hot or exhausted; for tasks strictly requiring High capability (such as complex design or 3D modeling), keep High and wait for reset. On Med or High tasks with delegation allowed, steer routine implementation/dev subtasks to tier:low."

export interface SmartRoutePolicy {
  tierRules: Record<string, string>
  generalRules: string
  fallbackTier: string
  quotaPolicy: SmartRouteQuotaPolicy
  hourlyCap: number
  timeoutSeconds: number
  defaultDelegationTier: string | null
}

export const DEFAULT_SMART_ROUTE_POLICY: SmartRoutePolicy = {
  tierRules: { ...DEFAULT_TIER_RULES },
  generalRules: DEFAULT_SMART_ROUTE_GENERAL_RULES,
  fallbackTier: 'Low',
  quotaPolicy: 'rule-guided',
  hourlyCap: DEFAULT_SMART_ROUTE_HOURLY_CAP,
  timeoutSeconds: DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS,
  defaultDelegationTier: 'Low'
}

export interface SmartRouteDecision {
  status: 'pending' | 'decided' | 'fallback'
  tier?: string | null
  featureTags?: string[]
  delegationTiers?: string[]
  why: string
  basis: 'controller' | 'fallback'
  consultId?: string | null
  decidedAt?: number | null
  workerLabel?: string | null
  model?: string | null
  effort?: string | null
  dispatchWhy?: string | null
}

export function resolveSmartRoutePolicy(raw?: Partial<SmartRoutePolicy> | null): SmartRoutePolicy {
  const tierRules: Record<string, string> = { ...DEFAULT_TIER_RULES }
  if (raw?.tierRules && typeof raw.tierRules === 'object') {
    for (const [k, v] of Object.entries(raw.tierRules)) {
      const tag = asTierTag(k)
      if (!tag) continue
      if (typeof v === 'string') tierRules[tag] = v.trim()
    }
  }
  const quotaPolicy: SmartRouteQuotaPolicy =
    raw?.quotaPolicy === 'availability-first' ||
    raw?.quotaPolicy === 'strict-capability' ||
    raw?.quotaPolicy === 'rule-guided'
      ? raw.quotaPolicy
      : 'rule-guided'
  const fallbackTier = raw?.fallbackTier ? asTierTag(raw.fallbackTier) || 'Low' : 'Low'
  const hourlyCap =
    typeof raw?.hourlyCap === 'number' && Number.isFinite(raw.hourlyCap)
      ? Math.min(MAX_SMART_ROUTE_HOURLY_CAP, Math.max(MIN_SMART_ROUTE_HOURLY_CAP, Math.round(raw.hourlyCap)))
      : DEFAULT_SMART_ROUTE_HOURLY_CAP
  const timeoutSeconds =
    typeof raw?.timeoutSeconds === 'number' && Number.isFinite(raw.timeoutSeconds)
      ? Math.min(
          MAX_SMART_ROUTE_TIMEOUT_SECONDS,
          Math.max(MIN_SMART_ROUTE_TIMEOUT_SECONDS, Math.round(raw.timeoutSeconds))
        )
      : DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS
  const defaultDelegationTier =
    raw?.defaultDelegationTier === null
      ? null
      : typeof raw?.defaultDelegationTier === 'string' && raw.defaultDelegationTier.trim()
        ? asTierTag(raw.defaultDelegationTier)
        : 'Low'
  const generalRules =
    typeof raw?.generalRules === 'string' ? raw.generalRules.trim() : DEFAULT_SMART_ROUTE_GENERAL_RULES

  return {
    tierRules,
    generalRules,
    fallbackTier,
    quotaPolicy,
    hourlyCap,
    timeoutSeconds,
    defaultDelegationTier
  }
}
