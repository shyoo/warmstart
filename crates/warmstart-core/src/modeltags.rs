//! Tags on a worker's `(model, effort)` pair, and the tags a task requires of it.
//!
//! Ported from `src/shared/modeltags.ts`.

use crate::modelclass::{default_model_class, model_class_label, ModelClass, MODEL_CLASSES};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

/// Longest a tag may be, in characters (UTF-16 code units matching JS `.length`).
pub const MAX_TAG_LENGTH: usize = 24;
/// Most tags one pair, or one task's requirement, may carry.
pub const MAX_TAGS: usize = 12;

/// The three tags offered before an operator has made any: the old capability classes.
pub const BUILTIN_TAGS: [&str; 3] = ["High", "Med", "Low"];

/// The marker that makes an operator's own tag a capability tier: `Tier:Ultra`.
pub const TIER_PREFIX: &str = "Tier:";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaggedRoute {
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaggedWorker {
    #[serde(default)]
    pub model_routes: Option<Vec<TaggedRoute>>,
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_space && !out.is_empty() {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// One tag as stored: trimmed, inner whitespace collapsed, spelling kept. Empty when nothing is left.
fn clean_one(tag: &str) -> String {
    collapse_whitespace(tag.trim())
}

/// A tag's identity: case-insensitive, whitespace-collapsed.
/// `ZDR` and `zdr` are one tag; `tier:low` and `Low` are one tier.
pub fn tag_key(tag: &str) -> String {
    let raw = clean_one(tag).to_lowercase();
    let stripped = raw.strip_prefix("tier:").map(str::trim).unwrap_or(&raw);
    if stripped == "medium" || stripped == "med" {
        return "med".to_string();
    }
    if stripped == "low" || stripped == "high" {
        return stripped.to_string();
    }
    raw
}

/// The tags in `input`, deduplicated by identity (first spelling wins), empties dropped, order kept.
pub fn clean_tags(input: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in input {
        let tag = clean_one(raw);
        if tag.is_empty() {
            continue;
        }
        let key = tag_key(&tag);
        if seen.insert(key) {
            out.push(tag);
        }
    }
    out
}

/// Lenient reader of untrusted JSON tag arrays matching `cleanTags(input: unknown)`.
pub fn clean_tags_json(input: &Value) -> Vec<String> {
    let Some(arr) = input.as_array() else {
        return vec![];
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in arr {
        let Some(s) = raw.as_str() else {
            continue;
        };
        let tag = clean_one(s);
        if tag.is_empty() {
            continue;
        }
        let key = tag_key(&tag);
        if seen.insert(key) {
            out.push(tag);
        }
    }
    out
}

/// Strict tag validation for input from a person or an agent.
pub fn check_tags(input: Option<&Value>, what: &str) -> Result<Vec<String>, String> {
    let Some(val) = input else {
        return Ok(vec![]);
    };
    if val.is_null() {
        return Ok(vec![]);
    }
    let Some(arr) = val.as_array() else {
        return Err(format!("{what} must be a list of tags"));
    };
    let mut strings = Vec::with_capacity(arr.len());
    for raw in arr {
        let Some(s) = raw.as_str() else {
            return Err(format!("{what} must contain only text"));
        };
        let cleaned = clean_one(s);
        if cleaned.encode_utf16().count() > MAX_TAG_LENGTH {
            let prefix: String = cleaned.chars().take(MAX_TAG_LENGTH).collect();
            return Err(format!(
                "tag '{prefix}…' in {what} is longer than {MAX_TAG_LENGTH} characters"
            ));
        }
        strings.push(s.to_string());
    }
    let tags = clean_tags(&strings);
    if tags.len() > MAX_TAGS {
        return Err(format!("{what} may name at most {MAX_TAGS} tags"));
    }
    Ok(tags)
}

/// A custom tier's name without its marker, or `None` when `tag` is not one.
fn custom_tier_name(tag: &str) -> Option<String> {
    let t = clean_one(tag);
    let prefix = t.get(..TIER_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(TIER_PREFIX) {
        return None;
    }
    let name = t[TIER_PREFIX.len()..].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// A capability class as the tag that replaced it: `med` -> `Med`.
pub fn class_tag(model_class: ModelClass) -> &'static str {
    match model_class {
        ModelClass::Med => "Med",
        other => model_class_label(other),
    }
}

/// The capability class a tag spells, if it spells one (`High`, `high`, `Medium`, and `Med` all do).
pub fn tag_class(tag: &str) -> Option<ModelClass> {
    let key = tag_key(tag);
    if key == "medium" {
        return Some(ModelClass::Med);
    }
    MODEL_CLASSES.into_iter().find(|&c| {
        let label = match c {
            ModelClass::High => "high",
            ModelClass::Med => "med",
            ModelClass::Low => "low",
        };
        label == key
    })
}

/// `tag` as an operator's custom capability tier (`Ultra` -> `Tier:Ultra`);
/// built-in tiers normalize to `High`/`Med`/`Low`.
pub fn as_tier_tag(tag: &str) -> String {
    let t = clean_one(tag);
    if t.is_empty() {
        return t;
    }
    if let Some(cls) = tag_class(&t) {
        return class_tag(cls).to_string();
    }
    if let Some(custom) = custom_tier_name(&t) {
        return format!("{TIER_PREFIX}{custom}");
    }
    format!("{TIER_PREFIX}{t}")
}

/// How a tag reads to a person: a custom tier loses its `Tier:` marker, built-in tiers read `High`/`Med`/`Low`.
pub fn tag_display(tag: &str) -> String {
    if let Some(cls) = tag_class(tag) {
        return class_tag(cls).to_string();
    }
    custom_tier_name(tag).unwrap_or_else(|| tag.to_string())
}

/// A tier tag as its canonical slug: `tier:high`, `tier:med`, `tier:low`, `tier:ultra`.
pub fn tier_slug(tag: &str) -> String {
    if let Some(cls) = tag_class(tag) {
        let slug = match cls {
            ModelClass::High => "high",
            ModelClass::Med => "med",
            ModelClass::Low => "low",
        };
        return format!("tier:{slug}");
    }
    let name = custom_tier_name(tag)
        .unwrap_or_else(|| clean_one(tag))
        .to_lowercase();
    format!("tier:{name}")
}

/// How a tier reads in Settings > Auto model: `High tier`, `Med tier`, `Low tier`, `Ultra tier`.
pub fn tier_heading(tag: &str) -> String {
    format!("{} tier", tag_display(tag))
}

/// Is `tag` a capability tier: `Low`, `Med`, `High` (or their aliases), or a custom `Tier:<name>`?
pub fn is_tier_tag(tag: &str) -> bool {
    tag_class(tag).is_some() || custom_tier_name(tag).is_some()
}

/// Enforce exclusive tier selection on a task's tag list: at most one capability tier tag may be
/// selected (the last tier tag wins when replacing), while all orthogonal feature tags are kept in order.
pub fn with_exclusive_tier(tags: Option<&[String]>) -> Vec<String> {
    let cleaned = match tags {
        Some(t) => clean_tags(t),
        None => return vec![],
    };
    let last_tier_idx = cleaned.iter().rposition(|t| is_tier_tag(t));
    let mut out = Vec::with_capacity(cleaned.len());
    for (i, t) in cleaned.into_iter().enumerate() {
        if is_tier_tag(&t) {
            if Some(i) != last_tier_idx {
                continue;
            }
            if let Some(cls) = tag_class(&t) {
                out.push(class_tag(cls).to_string());
            } else {
                out.push(as_tier_tag(&t));
            }
        } else {
            out.push(t);
        }
    }
    out
}

/// Toggle `tag` inside `selected` with exclusive tier semantics.
pub fn toggle_exclusive_tier_tag(selected: &[String], tag: &str) -> Vec<String> {
    let key = tag_key(tag);
    if selected.iter().any(|t| tag_key(t) == key) {
        return selected
            .iter()
            .filter(|t| tag_key(t) != key)
            .cloned()
            .collect();
    }
    if is_tier_tag(tag) {
        let canonical = match tag_class(tag) {
            Some(cls) => class_tag(cls).to_string(),
            None => as_tier_tag(tag),
        };
        let mut out = Vec::with_capacity(selected.len() + 1);
        out.push(canonical);
        out.extend(selected.iter().filter(|t| !is_tier_tag(t)).cloned());
        return out;
    }
    let mut out = selected.to_vec();
    out.push(tag.to_string());
    out
}

/// Does a pair carrying `have` satisfy a task requiring `need`?
///
/// Capability tiers are evaluated as OR; feature tags are evaluated as AND.
pub fn matches_model_tags(have: Option<&[String]>, need: Option<&[String]>) -> bool {
    let Some(need) = need else {
        return true;
    };
    if need.is_empty() {
        return true;
    }
    let Some(have) = have else {
        return false;
    };
    if have.is_empty() {
        return false;
    }
    let keys: HashSet<String> = have.iter().map(|t| tag_key(t)).collect();
    let mut has_tier_need = false;
    let mut tier_matched = false;
    for t in need {
        if is_tier_tag(t) {
            has_tier_need = true;
            if keys.contains(&tag_key(t)) {
                tier_matched = true;
            }
        } else if !keys.contains(&tag_key(t)) {
            return false;
        }
    }
    !has_tier_need || tier_matched
}

/// Alias for `matches_model_tags`.
pub fn has_all_tags(have: Option<&[String]>, need: Option<&[String]>) -> bool {
    matches_model_tags(have, need)
}

/// The requirement not met by `have`, for the hold reason: `ZDR + Audio` minus `ZDR` is `Audio`.
pub fn missing_tags(have: Option<&[String]>, need: Option<&[String]>) -> Vec<String> {
    let Some(need) = need else {
        return vec![];
    };
    if need.is_empty() {
        return vec![];
    }
    let keys: HashSet<String> = have
        .unwrap_or(&[])
        .iter()
        .map(|t| tag_key(t))
        .collect();
    let tier_need: Vec<&String> = need.iter().filter(|t| is_tier_tag(t)).collect();
    let feature_need: Vec<&String> = need.iter().filter(|t| !is_tier_tag(t)).collect();

    let missing_tiers: Vec<String> =
        if !tier_need.is_empty() && !tier_need.iter().any(|t| keys.contains(&tag_key(t))) {
            tier_need.into_iter().cloned().collect()
        } else {
            vec![]
        };
    let missing_features: Vec<String> = feature_need
        .into_iter()
        .filter(|t| !keys.contains(&tag_key(t)))
        .cloned()
        .collect();

    let mut out = missing_tiers;
    out.extend(missing_features);
    out
}

/// The same set, whatever the order or case — what "unchanged" means when comparing two selections.
pub fn same_tags(a: Option<&[String]>, b: Option<&[String]>) -> bool {
    let ka: HashSet<String> = a.unwrap_or(&[]).iter().map(|t| tag_key(t)).collect();
    let kb: HashSet<String> = b.unwrap_or(&[]).iter().map(|t| tag_key(t)).collect();
    ka == kb
}

/// How a requirement reads in a pill, a hold reason, and a log line.
pub fn tags_label(tags: &[String]) -> String {
    if tags.is_empty() {
        return String::new();
    }
    let tier_need: Vec<String> = tags
        .iter()
        .filter(|t| is_tier_tag(t))
        .map(|t| tag_display(t))
        .collect();
    let feature_need: Vec<&str> = tags
        .iter()
        .filter(|t| !is_tier_tag(t))
        .map(String::as_str)
        .collect();

    if tier_need.len() > 1 {
        let tier_part = tier_need.join(" | ");
        if !feature_need.is_empty() {
            return format!("({tier_part}) + {}", feature_need.join(" + "));
        }
        return tier_part;
    }

    tags.iter()
        .map(|t| tag_display(t))
        .collect::<Vec<_>>()
        .join(" + ")
}

/// The tag a model carries before an operator says otherwise: its built-in class.
pub fn inferred_tags(model: Option<&str>) -> Vec<String> {
    vec![class_tag(default_model_class(model)).to_string()]
}

/// Every tag the fleet knows, for a picker's suggestions: the built-ins, then each tag any pair
/// carries, first spelling kept.
pub fn fleet_tags(workers: &[Option<TaggedWorker>]) -> Vec<String> {
    let mut all: Vec<String> = BUILTIN_TAGS.iter().map(|s| (*s).to_string()).collect();
    for w in workers.iter().flatten() {
        for r in w.model_routes.as_deref().unwrap_or(&[]) {
            if let Some(tags) = &r.tags {
                all.extend(tags.iter().cloned());
            }
        }
    }
    clean_tags(&all)
}

/// A requirement as stored from the old `modelClass` spelling.
pub fn tags_from_legacy_class(model_class: Option<&str>) -> Result<Vec<String>, String> {
    let Some(mc) = model_class else {
        return Ok(vec![]);
    };
    if mc.is_empty() {
        return Ok(vec![]);
    }
    let found = MODEL_CLASSES.into_iter().find(|&c| {
        let name = match c {
            ModelClass::High => "high",
            ModelClass::Med => "med",
            ModelClass::Low => "low",
        };
        name == mc
    });
    match found {
        Some(cls) => Ok(vec![class_tag(cls).to_string()]),
        None => Err(format!("invalid modelClass '{mc}'")),
    }
}

/// A stored JSON object that may still carry the old single class, with the class turned into one tag.
pub fn upgrade_legacy_class(value: Value, class_key: &str, tags_key: &str) -> Value {
    let Value::Object(mut obj) = value else {
        return value;
    };
    if !obj.contains_key(class_key) {
        return Value::Object(obj);
    }
    let legacy = obj.remove(class_key);
    if !obj.contains_key(tags_key) {
        if let Some(Value::String(s)) = legacy {
            let found = MODEL_CLASSES.into_iter().find(|&c| {
                let name = match c {
                    ModelClass::High => "high",
                    ModelClass::Med => "med",
                    ModelClass::Low => "low",
                };
                name == s
            });
            if let Some(cls) = found {
                obj.insert(
                    tags_key.to_string(),
                    Value::Array(vec![Value::String(class_tag(cls).to_string())]),
                );
            }
        }
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tag_normalization() {
        let cleaned = clean_tags(&[
            "  ZDR ".into(),
            "zdr".into(),
            "Audio".into(),
            "".into(),
            "   ".into(),
            "Long   name".into(),
            "long name".into(),
        ]);
        assert_eq!(cleaned, vec!["ZDR", "Audio", "Long name"]);

        assert_eq!(clean_tags_json(&Value::Null), Vec::<String>::new());
        assert_eq!(clean_tags_json(&json!("ZDR")), Vec::<String>::new());
        assert_eq!(clean_tags_json(&json!(["ZDR", 7, null, {"a": 1}])), vec!["ZDR"]);
    }

    #[test]
    fn check_tags_validation() {
        let too_long = "x".repeat(MAX_TAG_LENGTH + 1);
        let err = check_tags(Some(&json!([too_long])), "tags").unwrap_err();
        assert!(err.contains("longer than 24"));

        let exact = "x".repeat(MAX_TAG_LENGTH);
        assert_eq!(check_tags(Some(&json!([exact])), "tags").unwrap().len(), 1);

        assert!(check_tags(Some(&json!("ZDR")), "modelTags")
            .unwrap_err()
            .contains("must be a list"));
        assert!(check_tags(Some(&json!([1])), "modelTags")
            .unwrap_err()
            .contains("only text"));
        let many: Vec<String> = (0..=MAX_TAGS).map(|i| format!("t{i}")).collect();
        assert!(check_tags(Some(&json!(many)), "modelTags")
            .unwrap_err()
            .contains("at most 12"));
        assert_eq!(
            check_tags(Some(&json!(["a", "A", " "])), "modelTags").unwrap(),
            vec!["a"]
        );
        assert_eq!(check_tags(None, "modelTags").unwrap(), Vec::<String>::new());
        assert_eq!(
            check_tags(Some(&Value::Null), "modelTags").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn matching_tier_or_feature_and() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(matches_model_tags(Some(&s(&["Med"])), Some(&s(&["High", "Med"]))));
        assert!(matches_model_tags(Some(&s(&["High"])), Some(&s(&["High", "Med"]))));
        assert!(!matches_model_tags(Some(&s(&["Low"])), Some(&s(&["High", "Med"]))));
        assert!(matches_model_tags(
            Some(&s(&["Med", "Audio"])),
            Some(&s(&["High", "Med", "Audio"]))
        ));
        assert!(!matches_model_tags(
            Some(&s(&["Med"])),
            Some(&s(&["High", "Med", "Audio"]))
        ));

        assert!(has_all_tags(
            Some(&s(&["ZDR", "Audio", "High"])),
            Some(&s(&["audio", "ZDR"]))
        ));
        assert!(!has_all_tags(
            Some(&s(&["ZDR"])),
            Some(&s(&["ZDR", "Audio"]))
        ));
        assert_eq!(
            missing_tags(Some(&s(&["ZDR"])), Some(&s(&["zdr", "Audio"]))),
            vec!["Audio"]
        );

        assert!(has_all_tags(Some(&[]), Some(&[])));
        assert!(has_all_tags(None, None));
        assert!(!has_all_tags(Some(&[]), Some(&s(&["Low"]))));
        assert!(!has_all_tags(None, Some(&s(&["Low"]))));

        assert!(same_tags(Some(&s(&["A", "b"])), Some(&s(&["B", "a"]))));
        assert!(!same_tags(Some(&s(&["A"])), Some(&s(&["A", "B"]))));
        assert!(same_tags(None, Some(&[])));

        assert_eq!(tags_label(&s(&["ZDR", "Audio"])), "ZDR + Audio");
        assert_eq!(tags_label(&s(&["High", "Med"])), "High | Med");
        assert_eq!(
            tags_label(&s(&["High", "Med", "Audio"])),
            "(High | Med) + Audio"
        );
        assert_eq!(tags_label(&s(&["High", "Audio"])), "High + Audio");
        assert_eq!(tags_label(&s(&["High"])), "High");
    }

    #[test]
    fn custom_tiers_and_legacy_upgrade() {
        assert_eq!(as_tier_tag("Ultra"), "Tier:Ultra");
        assert_eq!(as_tier_tag("High"), "High");
        assert!(is_tier_tag("Tier:Ultra"));
        assert!(!is_tier_tag("tier:"));
        assert!(!is_tier_tag("Ultra"));
        assert_eq!(tag_display("Tier:Ultra"), "Ultra");

        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(matches_model_tags(
            Some(&s(&["Tier:Ultra"])),
            Some(&s(&["High", "Tier:Ultra"]))
        ));
        assert_eq!(
            with_exclusive_tier(Some(&s(&["High", "Audio", "Low"]))),
            vec!["Audio", "Low"]
        );
        assert_eq!(
            with_exclusive_tier(Some(&s(&["tier:high", "tier:med", "ZDR"]))),
            vec!["Med", "ZDR"]
        );
        assert_eq!(
            toggle_exclusive_tier_tag(&s(&["High", "Audio"]), "Low"),
            vec!["Low", "Audio"]
        );
        assert_eq!(
            toggle_exclusive_tier_tag(&s(&["High", "Audio"]), "High"),
            vec!["Audio"]
        );
        assert_eq!(
            toggle_exclusive_tier_tag(&s(&["High", "Audio"]), "ZDR"),
            vec!["High", "Audio", "ZDR"]
        );

        assert_eq!(tier_slug("High"), "tier:high");
        assert_eq!(tier_slug("tier:low"), "tier:low");
        assert_eq!(tier_slug("Tier:Ultra"), "tier:ultra");
        assert_eq!(tier_heading("High"), "High tier");
        assert_eq!(tier_heading("Tier:Ultra"), "Ultra tier");

        assert_eq!(tags_from_legacy_class(Some("low")).unwrap(), vec!["Low"]);
        assert_eq!(tags_from_legacy_class(None).unwrap(), Vec::<String>::new());
        assert!(tags_from_legacy_class(Some("ultra"))
            .unwrap_err()
            .contains("invalid modelClass 'ultra'"));

        assert_eq!(
            upgrade_legacy_class(json!({"model": "x", "modelClass": "high"}), "modelClass", "modelTags"),
            json!({"model": "x", "modelTags": ["High"]})
        );
        assert_eq!(
            upgrade_legacy_class(
                json!({"modelClass": "high", "modelTags": ["ZDR"]}),
                "modelClass",
                "modelTags"
            ),
            json!({"modelTags": ["ZDR"]})
        );
        assert_eq!(
            upgrade_legacy_class(json!({"modelClass": "ultra"}), "modelClass", "modelTags"),
            json!({})
        );
    }

    #[test]
    fn fleet_tags_collects_builtins_then_routes() {
        let workers: Vec<Option<TaggedWorker>> = serde_json::from_value(json!([
            { "modelRoutes": [{ "tags": ["ZDR", "High"] }, { "tags": ["audio"] }] },
            { "modelRoutes": [{ "tags": ["Audio", "XHigh"] }] },
            null,
            { "modelRoutes": null }
        ]))
        .unwrap();
        assert_eq!(
            fleet_tags(&workers),
            vec!["High", "Med", "Low", "ZDR", "audio", "XHigh"]
        );
    }
}
