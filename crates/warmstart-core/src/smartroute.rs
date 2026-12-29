//! Smart Route policy and per-task decision provenance types.
//!
//! Mirrors `src/shared/smartroute.ts` so the daemon, settings RPC, scheduler, and UI agree on
//! defaults, clamping bounds, and serialized JSON shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::modeltags::as_tier_tag;

pub const DEFAULT_SMART_ROUTE_HOURLY_CAP: i64 = 60;
pub const MIN_SMART_ROUTE_HOURLY_CAP: i64 = 1;
pub const MAX_SMART_ROUTE_HOURLY_CAP: i64 = 500;

pub const DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS: i64 = 45;
pub const MIN_SMART_ROUTE_TIMEOUT_SECONDS: i64 = 15;
pub const MAX_SMART_ROUTE_TIMEOUT_SECONDS: i64 = 180;

pub const DEFAULT_HIGH_TIER_RULE: &str =
    "Complex architecture or system design, 3D model / visual-spatial work, hard root-cause debugging, or high-stakes reasoning.";
pub const DEFAULT_MED_TIER_RULE: &str =
    "Long-term moderate design work, multi-turn orchestration or conversations, planning, and coordination (delegating routine dev work to tier:low).";
pub const DEFAULT_LOW_TIER_RULE: &str =
    "Most routine development work: feature implementation, bug fixes, tests, refactoring, documentation, and delegated dev subtasks.";
pub const DEFAULT_SMART_ROUTE_GENERAL_RULES: &str =
    "Pick the lowest tier that satisfies the task's capability requirements. For borderline tasks, prefer stepping down to a tier with spare quota when the preferred tier is hot or exhausted; for tasks strictly requiring High capability (such as complex design or 3D modeling), keep High and wait for reset. On Med or High tasks with delegation allowed, steer routine implementation/dev subtasks to tier:low.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SmartRouteQuotaPolicy {
    /// Borderline tasks may step down toward spare tiers; strict capability matches keep their tier.
    #[default]
    RuleGuided,
    /// Prefer stepping across/down to capable tiers with spare quota so work rarely waits.
    AvailabilityFirst,
    /// Choose purely by task capability rules; quota balancing happens only inside the chosen tier.
    StrictCapability,
}

impl SmartRouteQuotaPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuleGuided => "rule-guided",
            Self::AvailabilityFirst => "availability-first",
            Self::StrictCapability => "strict-capability",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rule-guided" | "rule_guided" => Some(Self::RuleGuided),
            "availability-first" | "availability_first" => Some(Self::AvailabilityFirst),
            "strict-capability" | "strict_capability" => Some(Self::StrictCapability),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartRoutePolicy {
    #[serde(default)]
    pub tier_rules: BTreeMap<String, String>,
    #[serde(default)]
    pub general_rules: String,
    #[serde(default = "default_fallback_tier")]
    pub fallback_tier: String,
    #[serde(default)]
    pub quota_policy: SmartRouteQuotaPolicy,
    #[serde(default = "default_hourly_cap")]
    pub hourly_cap: i64,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: i64,
    #[serde(default = "default_delegation_tier")]
    pub default_delegation_tier: Option<String>,
}

fn default_fallback_tier() -> String {
    "Low".to_string()
}

fn default_hourly_cap() -> i64 {
    DEFAULT_SMART_ROUTE_HOURLY_CAP
}

fn default_timeout_seconds() -> i64 {
    DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS
}

fn default_delegation_tier() -> Option<String> {
    Some("Low".to_string())
}

pub fn default_tier_rules() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("High".to_string(), DEFAULT_HIGH_TIER_RULE.to_string());
    map.insert("Med".to_string(), DEFAULT_MED_TIER_RULE.to_string());
    map.insert("Low".to_string(), DEFAULT_LOW_TIER_RULE.to_string());
    map
}

pub fn default_smart_route_policy() -> SmartRoutePolicy {
    SmartRoutePolicy {
        tier_rules: default_tier_rules(),
        general_rules: DEFAULT_SMART_ROUTE_GENERAL_RULES.to_string(),
        fallback_tier: default_fallback_tier(),
        quota_policy: SmartRouteQuotaPolicy::RuleGuided,
        hourly_cap: DEFAULT_SMART_ROUTE_HOURLY_CAP,
        timeout_seconds: DEFAULT_SMART_ROUTE_TIMEOUT_SECONDS,
        default_delegation_tier: default_delegation_tier(),
    }
}

impl Default for SmartRoutePolicy {
    fn default() -> Self {
        default_smart_route_policy()
    }
}

/// Sanitize untrusted JSON into a valid [`SmartRoutePolicy`], merging missing fields from defaults
/// and clamping numeric bounds.
pub fn sanitize_smart_route_policy(raw: &Value) -> SmartRoutePolicy {
    let mut policy = default_smart_route_policy();
    let Some(obj) = raw.as_object() else {
        return policy;
    };

    if let Some(rules_obj) = obj.get("tierRules").and_then(Value::as_object) {
        for (k, v) in rules_obj {
            let tag = as_tier_tag(k);
            if tag.is_empty() {
                continue;
            }
            if let Some(text) = v.as_str() {
                policy
                    .tier_rules
                    .insert(tag, text.trim().chars().take(1_200).collect());
            }
        }
    }

    if let Some(general) = obj.get("generalRules").and_then(Value::as_str) {
        policy.general_rules = general.trim().chars().take(4_000).collect();
    }

    if let Some(fb) = obj.get("fallbackTier").and_then(Value::as_str) {
        let tag = as_tier_tag(fb);
        if !tag.is_empty() {
            policy.fallback_tier = tag;
        }
    }

    if let Some(qp) = obj
        .get("quotaPolicy")
        .and_then(Value::as_str)
        .and_then(SmartRouteQuotaPolicy::parse_str)
    {
        policy.quota_policy = qp;
    }

    if let Some(cap) = obj.get("hourlyCap").and_then(Value::as_i64) {
        policy.hourly_cap = cap.clamp(MIN_SMART_ROUTE_HOURLY_CAP, MAX_SMART_ROUTE_HOURLY_CAP);
    } else if let Some(cap) = obj.get("hourlyCap").and_then(Value::as_f64) {
        if cap.is_finite() {
            policy.hourly_cap =
                (cap.round() as i64).clamp(MIN_SMART_ROUTE_HOURLY_CAP, MAX_SMART_ROUTE_HOURLY_CAP);
        }
    }

    if let Some(timeout) = obj.get("timeoutSeconds").and_then(Value::as_i64) {
        policy.timeout_seconds = timeout.clamp(
            MIN_SMART_ROUTE_TIMEOUT_SECONDS,
            MAX_SMART_ROUTE_TIMEOUT_SECONDS,
        );
    } else if let Some(timeout) = obj.get("timeoutSeconds").and_then(Value::as_f64) {
        if timeout.is_finite() {
            policy.timeout_seconds = (timeout.round() as i64).clamp(
                MIN_SMART_ROUTE_TIMEOUT_SECONDS,
                MAX_SMART_ROUTE_TIMEOUT_SECONDS,
            );
        }
    }

    if let Some(dt) = obj.get("defaultDelegationTier") {
        if dt.is_null() {
            policy.default_delegation_tier = None;
        } else if let Some(s) = dt.as_str() {
            let tag = as_tier_tag(s);
            policy.default_delegation_tier = (!tag.is_empty()).then_some(tag);
        }
    }

    policy
}

/// Recorded Smart Route decision stored on `task.constraints_json` under `"smartRoute"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartRouteDecision {
    /// `"pending"` | `"decided"` | `"fallback"`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feature_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegation_tiers: Vec<String>,
    #[serde(default)]
    pub why: String,
    /// `"controller"` | `"fallback"`
    #[serde(default)]
    pub basis: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consult_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_why: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_policy_matches_expected_defaults() {
        let p = default_smart_route_policy();
        assert_eq!(p.hourly_cap, 60);
        assert_eq!(p.timeout_seconds, 45);
        assert_eq!(p.fallback_tier, "Low");
        assert_eq!(p.default_delegation_tier.as_deref(), Some("Low"));
        assert_eq!(p.quota_policy, SmartRouteQuotaPolicy::RuleGuided);
        assert!(p.tier_rules.get("High").unwrap().contains("3D"));
        assert!(p.tier_rules.get("Med").unwrap().contains("orchestration"));
        assert!(p.tier_rules.get("Low").unwrap().contains("development"));
    }

    #[test]
    fn sanitize_merges_defaults_clamps_bounds_and_normalizes_tiers() {
        let p = sanitize_smart_route_policy(&json!({
            "tierRules": {
                "tier:high": "Custom high rule",
                "Ultra": "Custom ultra rule"
            },
            "fallbackTier": "tier:med",
            "quotaPolicy": "availability-first",
            "hourlyCap": 9999,
            "timeoutSeconds": 3,
            "defaultDelegationTier": null
        }));
        assert_eq!(p.tier_rules.get("High").map(String::as_str), Some("Custom high rule"));
        assert_eq!(p.tier_rules.get("Tier:Ultra").map(String::as_str), Some("Custom ultra rule"));
        // Missing built-ins kept from defaults
        assert_eq!(p.tier_rules.get("Low").map(String::as_str), Some(DEFAULT_LOW_TIER_RULE));
        assert_eq!(p.fallback_tier, "Med");
        assert_eq!(p.quota_policy, SmartRouteQuotaPolicy::AvailabilityFirst);
        assert_eq!(p.hourly_cap, MAX_SMART_ROUTE_HOURLY_CAP);
        assert_eq!(p.timeout_seconds, MIN_SMART_ROUTE_TIMEOUT_SECONDS);
        assert_eq!(p.default_delegation_tier, None);
    }

    #[test]
    fn sanitize_preserves_explicit_empty_rule_strings() {
        let p = sanitize_smart_route_policy(&json!({
            "tierRules": { "Low": "   " },
            "generalRules": ""
        }));
        assert_eq!(p.tier_rules.get("Low").map(String::as_str), Some(""));
        assert_eq!(p.general_rules, "");
    }
}
