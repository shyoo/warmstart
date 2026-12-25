//! Worker model routing tables, tags, and Auto Model tier projections.
//!
//! Ported from `src/shared/modelroutes.ts`.

use crate::modelclass::{default_model_class, ModelClass, MODEL_CLASSES};
use crate::modeltags::{
    as_tier_tag, class_tag, clean_tags, clean_tags_json, inferred_tags, is_tier_tag,
    matches_model_tags, tag_key, BUILTIN_TAGS,
};
use crate::orchestrator::{is_orchestrator_preset_id, OrchestratorPreset};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoute {
    pub model: String,
    pub effort: Option<String>,
    pub tags: Vec<String>,
    pub auto: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoModelTierEntry {
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoModelTier {
    pub tag: String,
    pub entries: Vec<AutoModelTierEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRouteIdentity {
    #[serde(default)]
    pub subscription_type: Option<String>,
    #[serde(default)]
    pub available_models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRouteView {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub model_routes: Option<Vec<ModelRoute>>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub default_models: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    pub identity: Option<WorkerRouteIdentity>,
    #[serde(default)]
    pub orchestrator_presets: Option<Vec<OrchestratorPreset>>,
}

/// Stored rows as this build reads them, whatever build wrote them.
pub fn read_routes(raw: &Value) -> Vec<ModelRoute> {
    let Some(arr) = raw.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for r in arr {
        let Some(obj) = r.as_object() else {
            continue;
        };
        let Some(model) = obj.get("model").and_then(Value::as_str) else {
            continue;
        };
        if model.is_empty() {
            continue;
        }
        let effort = obj
            .get("effort")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tags = match obj.get("tags") {
            Some(t) if t.is_array() => clean_tags_json(t),
            _ => {
                let legacy = obj
                    .get("modelClass")
                    .and_then(Value::as_str)
                    .and_then(|s| {
                        MODEL_CLASSES.into_iter().find(|&c| {
                            let name = match c {
                                ModelClass::High => "high",
                                ModelClass::Med => "med",
                                ModelClass::Low => "low",
                            };
                            name == s
                        })
                    });
                vec![class_tag(legacy.unwrap_or_else(|| default_model_class(Some(model)))).to_string()]
            }
        };
        let auto = obj.get("auto").and_then(Value::as_bool) == Some(true);
        out.push(ModelRoute {
            model: model.to_string(),
            effort,
            tags,
            auto,
        });
    }
    out
}

/// Does this worker's plan offer `model`? True wherever the account never said what it offers.
pub fn model_offered(worker: Option<&WorkerRouteView>, model: Option<&str>) -> bool {
    let Some(model) = model else {
        return true;
    };
    if model.is_empty() {
        return true;
    }
    if is_orchestrator_preset_id(Some(model)) {
        let Some(preset) = worker
            .and_then(|w| w.orchestrator_presets.as_deref())
            .and_then(|ps| ps.iter().find(|p| p.id == model))
        else {
            return false;
        };
        return model_offered(worker, Some(&preset.planner_model))
            && model_offered(worker, Some(&preset.executor_model));
    }
    let Some(offered) = worker
        .and_then(|w| w.identity.as_ref())
        .and_then(|id| id.available_models.as_deref())
    else {
        return true;
    };
    if offered.is_empty() {
        return true;
    }
    offered.iter().any(|m| m == model)
}

/// The same pairing, compared the way the table compares rows: model and effort, nothing else.
pub fn same_pair(
    a_model: Option<&str>,
    a_effort: Option<&str>,
    b_model: Option<&str>,
    b_effort: Option<&str>,
) -> bool {
    a_model == b_model && a_effort == b_effort
}

/// The tags a `(model, effort)` pair carries on this worker.
///
/// `effort`: `None` means effort omitted (`undefined` in TS), `Some(None)` means explicit `null`,
/// `Some(Some(e))` means specific effort string.
pub fn tags_on_worker(
    worker: Option<&WorkerRouteView>,
    model: Option<&str>,
    effort: Option<Option<&str>>,
) -> Vec<String> {
    let Some(model) = model else {
        return inferred_tags(model);
    };
    if model.is_empty() {
        return inferred_tags(Some(model));
    }
    let routes = worker
        .and_then(|w| w.model_routes.as_deref())
        .unwrap_or(&[]);
    let exact = match effort {
        Some(eff) => routes
            .iter()
            .find(|r| same_pair(Some(&r.model), r.effort.as_deref(), Some(model), eff)),
        None => None,
    };
    let any = exact.or_else(|| routes.iter().find(|r| r.model == model));
    match any {
        Some(r) => r.tags.clone(),
        None => inferred_tags(Some(model)),
    }
}

/// The pair a candidate named by model alone runs as under `tags` here, or `None` if none does.
pub fn pair_with_tags(
    worker: Option<&WorkerRouteView>,
    model: Option<&str>,
    preferred_effort: Option<&str>,
    tags: &[String],
) -> Option<AutoModelTierEntry> {
    let model = model.filter(|m| !m.is_empty())?;
    let rows: Vec<&ModelRoute> = worker
        .and_then(|w| w.model_routes.as_deref())
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.model == model)
        .collect();
    if rows.is_empty() {
        let inferred = inferred_tags(Some(model));
        return if matches_model_tags(Some(&inferred), Some(tags)) {
            Some(AutoModelTierEntry {
                model: model.to_string(),
                effort: preferred_effort.map(str::to_string),
            })
        } else {
            None
        };
    }
    let matching: Vec<&ModelRoute> = rows
        .into_iter()
        .filter(|r| matches_model_tags(Some(&r.tags), Some(tags)))
        .collect();
    let preferred_non_empty = preferred_effort.filter(|e| !e.is_empty());
    let row = preferred_non_empty
        .and_then(|pe| {
            matching
                .iter()
                .copied()
                .find(|r| r.effort.as_deref() == Some(pe))
        })
        .or_else(|| matching.iter().copied().find(|r| r.auto))
        .or_else(|| matching.first().copied());
    row.map(|r| AutoModelTierEntry {
        model: model.to_string(),
        effort: r.effort.clone(),
    })
}

/// Does a live session already fixed at `(model, effort)` satisfy `tags` on this worker?
pub fn session_matches_tags(
    worker: Option<&WorkerRouteView>,
    model: Option<&str>,
    effort: Option<&str>,
    tags: Option<&[String]>,
) -> bool {
    let Some(tags) = tags else {
        return true;
    };
    if tags.is_empty() {
        return true;
    }
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return false;
    };
    let rows: Vec<&ModelRoute> = worker
        .and_then(|w| w.model_routes.as_deref())
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.model == model)
        .collect();
    if rows.is_empty() {
        let inferred = inferred_tags(Some(model));
        return matches_model_tags(Some(&inferred), Some(tags));
    }
    let eff = effort.filter(|e| !e.is_empty());
    rows.into_iter().any(|r| {
        (eff.is_none() || r.effort.is_none() || r.effort.as_deref() == eff)
            && matches_model_tags(Some(&r.tags), Some(tags))
    })
}

/// The effort `model` runs at when the task asked for Auto Model with `tags`.
pub fn tag_bound_effort(
    worker: Option<&WorkerRouteView>,
    model: Option<&str>,
    effort: Option<&str>,
    tags: Option<&[String]>,
) -> Option<String> {
    let Some(tags) = tags.filter(|t| !t.is_empty()) else {
        return effort.map(str::to_string);
    };
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return effort.map(str::to_string);
    };
    pair_with_tags(worker, Some(model), effort, tags)
        .map(|p| p.effort)
        .unwrap_or_else(|| effort.map(str::to_string))
}

/// Why a model is refused on an account whose plan does not list it — the daemon's one wording.
pub fn not_offered(worker: &WorkerRouteView, model: &str) -> String {
    let label = worker.label.as_deref().unwrap_or("");
    let plan = worker
        .identity
        .as_ref()
        .and_then(|id| id.subscription_type.as_deref())
        .filter(|s| !s.is_empty());
    let plan_part = match plan {
        Some(p) => format!(" ({p} plan)"),
        None => String::new(),
    };
    let available = worker
        .identity
        .as_ref()
        .and_then(|id| id.available_models.as_deref())
        .unwrap_or(&[])
        .join(", ");
    format!("{label}{plan_part} does not offer '{model}' — its CLI lists only {available}")
}

/// Rows Auto Model may pick, in the operator's order.
pub fn auto_routes(worker: Option<&WorkerRouteView>) -> Vec<ModelRoute> {
    worker
        .and_then(|w| w.model_routes.as_deref())
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.auto && model_offered(worker, Some(&r.model)))
        .cloned()
        .collect()
}

/// Whether this worker names `model` anywhere it would willingly run it.
pub fn is_routable_model(worker: Option<&WorkerRouteView>, model: Option<&str>) -> bool {
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        return false;
    };
    let Some(w) = worker else {
        return false;
    };
    if w.model_routes
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .any(|r| r.model == model)
    {
        return true;
    }
    if w.default_model.as_deref() == Some(model) {
        return true;
    }
    w.default_models
        .as_ref()
        .is_some_and(|dm| dm.values().any(|v| v.as_deref() == Some(model)))
}

/// What Auto Model may pick on this worker, one pair per model, optionally narrowed to tags.
pub fn auto_candidates(
    worker: Option<&WorkerRouteView>,
    tags: Option<&[String]>,
) -> Vec<AutoModelTierEntry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in auto_routes(worker) {
        if !matches_model_tags(Some(&r.tags), tags) {
            continue;
        }
        if !seen.insert(r.model.clone()) {
            continue;
        }
        out.push(AutoModelTierEntry {
            model: r.model,
            effort: r.effort,
        });
    }
    out
}

/// The effort a dispatch on `model` inherits from this worker's rows.
pub fn route_effort_for(worker: Option<&WorkerRouteView>, model: Option<&str>) -> Option<String> {
    let model = model.filter(|m| !m.is_empty())?;
    let routes: Vec<&ModelRoute> = worker
        .and_then(|w| w.model_routes.as_deref())
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.model == model && r.effort.as_deref().is_some_and(|e| !e.is_empty()))
        .collect();
    routes
        .iter()
        .copied()
        .find(|r| r.auto)
        .or_else(|| routes.first().copied())
        .and_then(|r| r.effort.clone())
}

/// Fold legacy `routable`, `efforts`, and `classes` maps into `ModelRoute[]`.
pub fn routes_from_legacy(
    routable: Option<&[String]>,
    efforts: Option<&BTreeMap<String, Option<String>>>,
    classes: Option<&BTreeMap<String, ModelClass>>,
) -> Vec<ModelRoute> {
    let mut routes: Vec<ModelRoute> = Vec::new();
    let mut add = |model: &str, auto: bool| {
        if routes.iter().any(|r| r.model == model) {
            return;
        }
        let cls = classes
            .and_then(|c| c.get(model).copied())
            .unwrap_or_else(|| default_model_class(Some(model)));
        let effort = efforts
            .and_then(|e| e.get(model))
            .and_then(|v| v.clone());
        routes.push(ModelRoute {
            model: model.to_string(),
            effort,
            tags: vec![class_tag(cls).to_string()],
            auto,
        });
    };

    if let Some(list) = routable {
        for m in list {
            add(m, true);
        }
    }
    if let Some(eff_map) = efforts {
        for (m, eff) in eff_map {
            if eff.as_deref().is_some_and(|e| !e.is_empty()) {
                add(m, false);
            }
        }
    }
    if let Some(cls_map) = classes {
        for m in cls_map.keys() {
            add(m, false);
        }
    }
    routes
}

/// How a row reads in one line: `claude-opus-5-5 · high`, or the bare id where there is no effort.
pub fn route_label(model: &str, effort: Option<&str>) -> String {
    match effort.filter(|e| !e.is_empty()) {
        Some(eff) => format!("{model} · {eff}"),
        None => model.to_string(),
    }
}

/// How many models Auto Model can choose between here — one per model, however many efforts are ticked.
pub fn auto_model_count(worker: Option<&WorkerRouteView>) -> usize {
    let models: HashSet<String> = auto_routes(worker).into_iter().map(|r| r.model).collect();
    models.len()
}

/// Every tag this worker can honour for Auto Model.
pub fn routable_tags(
    worker: Option<&WorkerRouteView>,
    inherited_model: Option<&str>,
) -> Vec<String> {
    let Some(w) = worker else {
        return vec![];
    };
    let routes = auto_routes(Some(w));
    if !routes.is_empty() {
        let all: Vec<String> = routes.into_iter().flat_map(|r| r.tags).collect();
        return clean_tags(&all);
    }
    match inherited_model.filter(|m| !m.is_empty()) {
        Some(m) => clean_tags(&tags_on_worker(
            Some(w),
            Some(m),
            Some(w.default_effort.as_deref()),
        )),
        None => vec![],
    }
}

/// Could this worker take a task asking for Auto Model with `tags`, right now, by its table?
pub fn tags_routable(
    worker: Option<&WorkerRouteView>,
    tags: &[String],
    inherited_model: Option<&str>,
) -> bool {
    if tags.is_empty() {
        return true;
    }
    let Some(w) = worker else {
        return false;
    };
    if !auto_routes(Some(w)).is_empty() {
        return !auto_candidates(Some(w), Some(tags)).is_empty();
    }
    let Some(model) = inherited_model.filter(|m| !m.is_empty()) else {
        return false;
    };
    let have = tags_on_worker(Some(w), Some(model), Some(w.default_effort.as_deref()));
    matches_model_tags(Some(&have), Some(tags))
}

/// Parse and normalize stored `autoModelTiers` JSON.
pub fn read_auto_model_tiers(raw: &Value) -> Vec<AutoModelTier> {
    let Some(arr) = raw.as_array() else {
        return vec![];
    };
    let mut seen_tiers = HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(raw_tag) = obj.get("tag").and_then(Value::as_str) else {
            continue;
        };
        if raw_tag.trim().is_empty() {
            continue;
        }
        let tag = as_tier_tag(raw_tag);
        if tag.is_empty() {
            continue;
        }
        let key = tag_key(&tag);
        if !seen_tiers.insert(key) {
            continue;
        }
        let mut entries: Vec<AutoModelTierEntry> = Vec::new();
        if let Some(raw_entries) = obj.get("entries").and_then(Value::as_array) {
            for e in raw_entries {
                let Some(eobj) = e.as_object() else {
                    continue;
                };
                let Some(raw_model) = eobj.get("model").and_then(Value::as_str) else {
                    continue;
                };
                let model = raw_model.trim();
                if model.is_empty() {
                    continue;
                }
                let effort = eobj
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if entries
                    .iter()
                    .any(|x| same_pair(Some(&x.model), x.effort.as_deref(), Some(model), effort.as_deref()))
                {
                    continue;
                }
                entries.push(AutoModelTierEntry {
                    model: model.to_string(),
                    effort,
                });
            }
        }
        out.push(AutoModelTier { tag, entries });
    }
    out
}

/// Project fleet-wide `AutoModelTier[]` onto a worker's `ModelRoute[]`.
pub fn routes_from_auto_model_tiers(
    tiers: &[AutoModelTier],
    allowed_models: Option<&HashSet<String>>,
    existing_routes: Option<&[ModelRoute]>,
) -> Vec<ModelRoute> {
    let mut routes: Vec<ModelRoute> = Vec::new();
    for tier in tiers {
        let tier_tag = as_tier_tag(&tier.tag);
        if tier_tag.is_empty() {
            continue;
        }
        for entry in &tier.entries {
            if let Some(allowed) = allowed_models {
                if !allowed.contains(&entry.model) {
                    continue;
                }
            }
            if let Some(existing) = routes.iter_mut().find(|r| {
                same_pair(
                    Some(&r.model),
                    r.effort.as_deref(),
                    Some(&entry.model),
                    entry.effort.as_deref(),
                )
            }) {
                let mut combined = existing.tags.clone();
                combined.push(tier_tag.clone());
                existing.tags = clean_tags(&combined);
            } else {
                let prev = existing_routes.and_then(|rs| {
                    rs.iter().find(|r| {
                        same_pair(
                            Some(&r.model),
                            r.effort.as_deref(),
                            Some(&entry.model),
                            entry.effort.as_deref(),
                        )
                    })
                });
                let non_tier: Vec<String> = prev
                    .map(|p| {
                        p.tags
                            .iter()
                            .filter(|t| !is_tier_tag(t))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                let mut raw_tags = Vec::with_capacity(1 + non_tier.len());
                raw_tags.push(tier_tag.clone());
                raw_tags.extend(non_tier);
                routes.push(ModelRoute {
                    model: entry.model.clone(),
                    effort: entry.effort.clone(),
                    tags: clean_tags(&raw_tags),
                    auto: true,
                });
            }
        }
    }
    routes
}

fn ensure_tier_entry(
    tiers: &mut Vec<AutoModelTier>,
    index_by_key: &mut BTreeMap<String, usize>,
    raw_tag: &str,
) -> usize {
    let tag = as_tier_tag(raw_tag);
    let key = tag_key(&tag);
    if let Some(&idx) = index_by_key.get(&key) {
        return idx;
    }
    let idx = tiers.len();
    tiers.push(AutoModelTier {
        tag,
        entries: vec![],
    });
    index_by_key.insert(key, idx);
    idx
}

/// Derive `AutoModelTier[]` from existing workers' `modelRoutes`.
pub fn tiers_from_workers(
    workers: &[Option<WorkerRouteView>],
    extra_tier_tags: &[String],
) -> Vec<AutoModelTier> {
    let mut tiers: Vec<AutoModelTier> = Vec::new();
    let mut index_by_key: BTreeMap<String, usize> = BTreeMap::new();

    for b in BUILTIN_TAGS {
        ensure_tier_entry(&mut tiers, &mut index_by_key, b);
    }
    for t in extra_tier_tags {
        if is_tier_tag(t) {
            ensure_tier_entry(&mut tiers, &mut index_by_key, t);
        }
    }
    for w in workers.iter().flatten() {
        for r in w.model_routes.as_deref().unwrap_or(&[]) {
            if !r.auto {
                continue;
            }
            for t in &r.tags {
                if !is_tier_tag(t) {
                    continue;
                }
                let idx = ensure_tier_entry(&mut tiers, &mut index_by_key, t);
                if !tiers[idx].entries.iter().any(|e| {
                    same_pair(
                        Some(&e.model),
                        e.effort.as_deref(),
                        Some(&r.model),
                        r.effort.as_deref(),
                    )
                }) {
                    tiers[idx].entries.push(AutoModelTierEntry {
                        model: r.model.clone(),
                        effort: r.effort.clone(),
                    });
                }
            }
        }
    }
    tiers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modeltags::inferred_tags;
    use serde_json::json;

    fn row(model: &str, effort: Option<&str>, auto: bool, tags: Option<Vec<&str>>) -> ModelRoute {
        ModelRoute {
            model: model.to_string(),
            effort: effort.map(str::to_string),
            tags: match tags {
                Some(ts) => ts.into_iter().map(str::to_string).collect(),
                None => inferred_tags(Some(model)),
            },
            auto,
        }
    }

    #[test]
    fn auto_candidates_tags_and_routability() {
        let worker = WorkerRouteView {
            model_routes: Some(vec![
                row("claude-opus-5-5", Some("xhigh"), true, Some(vec!["High"])),
                row("claude-opus-5-5", Some("medium"), true, Some(vec!["Med"])),
                row("claude-opus-5", Some("high"), false, None),
                row("claude-sonnet-5", Some("high"), true, None),
                row("claude-haiku-4-5", None, false, None),
            ]),
            ..Default::default()
        };

        assert_eq!(
            auto_candidates(Some(&worker), None),
            vec![
                AutoModelTierEntry {
                    model: "claude-opus-5-5".into(),
                    effort: Some("xhigh".into()),
                },
                AutoModelTierEntry {
                    model: "claude-sonnet-5".into(),
                    effort: Some("high".into()),
                },
            ]
        );
        assert_eq!(
            auto_candidates(Some(&worker), Some(&["Med".into()])),
            vec![
                AutoModelTierEntry {
                    model: "claude-opus-5-5".into(),
                    effort: Some("medium".into()),
                },
                AutoModelTierEntry {
                    model: "claude-sonnet-5".into(),
                    effort: Some("high".into()),
                },
            ]
        );
        assert_eq!(auto_candidates(Some(&worker), Some(&["Low".into()])), vec![]);
        assert_eq!(auto_model_count(Some(&worker)), 2);

        assert_eq!(
            tags_on_worker(Some(&worker), Some("claude-opus-5-5"), Some(Some("medium"))),
            vec!["Med"]
        );
        assert_eq!(
            tags_on_worker(Some(&worker), Some("claude-opus-5-5"), None),
            vec!["High"]
        );
        assert_eq!(
            tags_on_worker(Some(&worker), Some("gpt-5.6-mini"), None),
            vec!["Low"]
        );

        assert!(is_routable_model(Some(&worker), Some("claude-opus-5-5")));
        assert!(is_routable_model(Some(&worker), Some("claude-opus-5")));
        assert!(!is_routable_model(Some(&worker), Some("claude-opus-4-8")));
    }

    #[test]
    fn pair_with_tags_and_tag_bound_effort() {
        let audio_on_weaker = WorkerRouteView {
            model_routes: Some(vec![
                row("claude-opus-5-5", Some("high"), true, Some(vec!["High"])),
                row(
                    "claude-opus-5-5",
                    Some("medium"),
                    true,
                    Some(vec!["Med", "Audio"]),
                ),
                row(
                    "claude-sonnet-5",
                    Some("high"),
                    true,
                    Some(vec!["High", "Audio"]),
                ),
            ]),
            ..Default::default()
        };

        assert_eq!(
            auto_candidates(Some(&audio_on_weaker), Some(&["Audio".into()])),
            vec![
                AutoModelTierEntry {
                    model: "claude-opus-5-5".into(),
                    effort: Some("medium".into()),
                },
                AutoModelTierEntry {
                    model: "claude-sonnet-5".into(),
                    effort: Some("high".into()),
                },
            ]
        );
        assert_eq!(
            auto_candidates(
                Some(&audio_on_weaker),
                Some(&["High".into(), "Audio".into()])
            ),
            vec![AutoModelTierEntry {
                model: "claude-sonnet-5".into(),
                effort: Some("high".into()),
            }]
        );
        assert_eq!(
            tag_bound_effort(
                Some(&audio_on_weaker),
                Some("claude-opus-5-5"),
                Some("high"),
                Some(&["Audio".into()])
            ),
            Some("medium".into())
        );
        assert_eq!(
            pair_with_tags(
                Some(&audio_on_weaker),
                Some("claude-opus-5-5"),
                Some("high"),
                &["High".into(), "Audio".into()]
            ),
            None
        );
    }

    #[test]
    fn read_routes_handles_legacy_and_malformed() {
        let read = read_routes(&json!([
            { "model": "claude-opus-5-5", "effort": "high", "modelClass": null, "auto": true },
            { "model": "claude-sonnet-5", "effort": "medium", "modelClass": "low", "auto": false },
            { "model": "claude-haiku-4-5", "effort": null, "tags": ["ZDR", "zdr", " "], "auto": true },
            { "model": "claude-opus-5", "effort": "low", "tags": [], "modelClass": "high", "auto": true },
            { "effort": "high" },
            "junk"
        ]));
        assert_eq!(
            read,
            vec![
                row("claude-opus-5-5", Some("high"), true, Some(vec!["High"])),
                row("claude-sonnet-5", Some("medium"), false, Some(vec!["Low"])),
                row("claude-haiku-4-5", None, true, Some(vec!["ZDR"])),
                row("claude-opus-5", Some("low"), true, Some(vec![])),
            ]
        );
        assert_eq!(read_routes(&Value::Null), vec![]);
    }

    #[test]
    fn session_matches_and_auto_tiers_roundtrip() {
        let w = WorkerRouteView {
            model_routes: Some(vec![
                row("claude-opus-5-5", Some("high"), true, Some(vec!["High"])),
                row("claude-opus-5-5", Some("medium"), true, Some(vec!["Med"])),
                row("gemini-4-hydrogen", Some("high"), true, Some(vec!["Low"])),
                row("gpt-6-luna", None, true, Some(vec!["Low"])),
            ]),
            ..Default::default()
        };
        assert!(session_matches_tags(
            Some(&w),
            Some("gemini-4-hydrogen"),
            Some("high"),
            Some(&["Low".into()])
        ));
        assert!(!session_matches_tags(
            Some(&w),
            Some("gemini-4-hydrogen"),
            Some("medium"),
            Some(&["Low".into()])
        ));
        assert!(session_matches_tags(
            Some(&w),
            Some("gpt-6-luna"),
            Some("medium"),
            Some(&["Low".into()])
        ));
        assert!(!session_matches_tags(
            Some(&w),
            None,
            None,
            Some(&["Low".into()])
        ));

        let tiers = read_auto_model_tiers(&json!([
            { "tag": "High", "entries": [{ "model": "claude-opus-5-5", "effort": "high" }] },
            { "tag": "Med", "entries": [{ "model": "claude-opus-5-5", "effort": "high" }] }
        ]));
        let projected = routes_from_auto_model_tiers(
            &tiers,
            None,
            Some(&[row(
                "claude-opus-5-5",
                Some("high"),
                true,
                Some(vec!["ZDR"]),
            )]),
        );
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].tags, vec!["High", "ZDR", "Med"]);
    }
}
