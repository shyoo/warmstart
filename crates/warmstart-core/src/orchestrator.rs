//! Named custom orchestrator presets (planner + executor model/effort pairs, t1451).
//!
//! Ported from `src/shared/orchestrator.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

pub const ORCHESTRATOR_PRESET_PREFIX: &str = "orchestrator:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorPreset {
    pub id: String,
    pub label: String,
    pub planner_model: String,
    pub planner_effort: Option<String>,
    pub executor_model: String,
    pub executor_effort: Option<String>,
}

/// True when `id` is a custom orchestrator preset ID (`orchestrator:<non-empty-slug>`).
pub fn is_orchestrator_preset_id(id: Option<&str>) -> bool {
    let Some(s) = id else {
        return false;
    };
    s.starts_with(ORCHESTRATOR_PRESET_PREFIX) && s.len() > ORCHESTRATOR_PRESET_PREFIX.len()
}

/// True when `id` names any orchestrator model (either a custom preset or a built-in orchestrator
/// slug such as `gemini-pro-orchestrator*`).
pub fn is_orchestrator_model_id(id: Option<&str>) -> bool {
    let Some(s) = id else {
        return false;
    };
    if s.is_empty() {
        return false;
    }
    if is_orchestrator_preset_id(Some(s)) {
        return true;
    }
    // Matches `/(?:^|-)orchestrator(?:$|-)/i`
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"orchestrator";
    let mut start = 0;
    while let Some(pos) = lower[start..].find("orchestrator") {
        let idx = start + pos;
        let left_ok = idx == 0 || bytes[idx - 1] == b'-';
        let end = idx + needle.len();
        let right_ok = end == bytes.len() || bytes[end] == b'-';
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Slugify a human preset name into a safe lowercase identifier segment.
pub fn orchestrator_preset_slug(label: &str) -> String {
    let lower = label.trim().to_lowercase();
    let mut slug = String::new();
    let mut prev_hyphen = true; // suppresses leading '-'
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            prev_hyphen = false;
        } else if !prev_hyphen {
            slug.push('-');
            prev_hyphen = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    let truncated: String = slug.chars().take(48).collect();
    if truncated.is_empty() {
        "custom".to_string()
    } else {
        truncated
    }
}

/// Mint a unique `orchestrator:<slug>` ID for a new preset.
pub fn make_orchestrator_preset_id<'a>(
    label: &str,
    existing_ids: impl IntoIterator<Item = &'a str>,
) -> String {
    let taken: HashSet<&str> = existing_ids.into_iter().collect();
    let base = format!("{ORCHESTRATOR_PRESET_PREFIX}{}", orchestrator_preset_slug(label));
    if !taken.contains(base.as_str()) {
        return base;
    }
    for i in 2..1000 {
        let candidate = format!("{base}-{i}");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{base}-{now_ms}")
}

/// Fallback human label when only the preset ID is in hand.
pub fn orchestrator_preset_label(id: &str) -> String {
    let slug = id.strip_prefix(ORCHESTRATOR_PRESET_PREFIX).unwrap_or(id);
    let words: Vec<String> = slug
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    let mut out: String = first.to_uppercase().collect();
                    out.push_str(chars.as_str());
                    out
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "Orchestrator".to_string()
    } else {
        format!("Orchestrator: {}", words.join(" "))
    }
}

/// Parse stored presets from JSON safely; malformed entries are skipped rather than crashing boot.
pub fn read_orchestrator_presets(raw: &Value) -> Vec<OrchestratorPreset> {
    let Some(arr) = raw.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !is_orchestrator_preset_id(Some(id)) || seen.contains(id) {
            continue;
        }
        let Some(label) = obj.get("label").and_then(Value::as_str) else {
            continue;
        };
        let label = label.trim();
        if label.is_empty() {
            continue;
        }
        let Some(planner_model) = obj.get("plannerModel").and_then(Value::as_str) else {
            continue;
        };
        let planner_model = planner_model.trim();
        if planner_model.is_empty() {
            continue;
        }
        let Some(executor_model) = obj.get("executorModel").and_then(Value::as_str) else {
            continue;
        };
        let executor_model = executor_model.trim();
        if executor_model.is_empty() {
            continue;
        }
        let planner_effort = obj
            .get("plannerEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let executor_effort = obj
            .get("executorEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        seen.insert(id.to_string());
        out.push(OrchestratorPreset {
            id: id.to_string(),
            label: label.to_string(),
            planner_model: planner_model.to_string(),
            planner_effort,
            executor_model: executor_model.to_string(),
            executor_effort,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preset_id_and_model_detection() {
        assert!(is_orchestrator_preset_id(Some("orchestrator:neon-sonnet")));
        assert!(!is_orchestrator_preset_id(Some("orchestrator:")));
        assert!(!is_orchestrator_preset_id(Some("gemini-pro-orchestrator")));
        assert!(!is_orchestrator_preset_id(None));

        assert!(is_orchestrator_model_id(Some("orchestrator:custom")));
        assert!(is_orchestrator_model_id(Some("gemini-pro-orchestrator")));
        assert!(is_orchestrator_model_id(Some("gemini-pro-orchestrator-v2")));
        assert!(!is_orchestrator_model_id(Some("gemini-4-hydrogen")));
    }

    #[test]
    fn slug_label_and_unique_id() {
        assert_eq!(orchestrator_preset_slug("  Neon + Sonnet! "), "neon-sonnet");
        assert_eq!(orchestrator_preset_slug("!!!"), "custom");
        assert_eq!(
            orchestrator_preset_label("orchestrator:neon-sonnet"),
            "Orchestrator: Neon Sonnet"
        );
        assert_eq!(
            make_orchestrator_preset_id("Neon Sonnet", ["orchestrator:neon-sonnet"]),
            "orchestrator:neon-sonnet-2"
        );
    }

    #[test]
    fn read_presets_skips_malformed_and_duplicates() {
        let parsed = read_orchestrator_presets(&json!([
            {
                "id": "orchestrator:p1",
                "label": " P1 ",
                "plannerModel": " gemini-4-neon ",
                "plannerEffort": " high ",
                "executorModel": " claude-sonnet-5-5 ",
                "executorEffort": "  "
            },
            {
                "id": "orchestrator:p1",
                "label": "Dup",
                "plannerModel": "a",
                "executorModel": "b"
            },
            { "id": "bad", "label": "X", "plannerModel": "a", "executorModel": "b" },
            "junk"
        ]));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].label, "P1");
        assert_eq!(parsed[0].planner_effort.as_deref(), Some("high"));
        assert_eq!(parsed[0].executor_effort, None);
    }
}
