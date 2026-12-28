//! Zero-token prompt complexity estimator matching `docs/routing.md` §3.5.
//!
//! Computes a `0.0..=1.0` score and [`ComplexityBand`] strictly from task metadata and prompt text,
//! with zero LLM calls and a readable basis string naming the strongest signals.

use serde::{Deserialize, Serialize};

use crate::scoring::ComplexityBand;

const LOW_UPPER: f64 = 0.34;
const MEDIUM_UPPER: f64 = 0.67;

const HIGH_VERBS: &[&str] = &[
    "refactor",
    "migrate",
    "redesign",
    "architect",
    "rewrite",
    "investigate",
];

const LOW_VERBS: &[&str] = &["typo", "rename", "bump", "comment", "tweak", "revert"];

#[derive(Debug, Clone, Default)]
pub struct ComplexityInput<'a> {
    pub title: &'a str,
    pub kind: &'a str,
    pub est_tokens: Option<i64>,
    pub needs_count: usize,
    pub attachment_count: usize,
    pub fan_out: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComplexityResult {
    pub score: f64,
    pub band: ComplexityBand,
    pub basis: String,
}

fn log_scale(value: f64, low: f64, high: f64) -> f64 {
    if !value.is_finite() || value <= low {
        return 0.0;
    }
    if value >= high {
        return 1.0;
    }
    ((value - low + 1.0).ln() / (high - low + 1.0).ln()).clamp(0.0, 1.0)
}

fn has_file_path(text: &str) -> bool {
    text.split_whitespace().any(|tok| {
        let t = tok.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';' | ':'));
        if t.starts_with("http://") || t.starts_with("https://") {
            return false;
        }
        let has_slash = t.contains('/') || t.contains('\\');
        let has_ext = t
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()));
        has_slash && has_ext
    })
}

fn list_item_count(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("- ")
                || trimmed.starts_with("* ")
                || trimmed
                    .split_once(". ")
                    .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        })
        .count()
}

fn verb_signal(text: &str) -> f64 {
    let mut has_high = false;
    let mut has_low = false;
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        if word.is_empty() {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if HIGH_VERBS.contains(&lower.as_str()) {
            has_high = true;
        }
        if LOW_VERBS.contains(&lower.as_str()) {
            has_low = true;
        }
    }
    match (has_high, has_low) {
        (true, false) => 1.0,
        (false, true) => 0.0,
        _ => 0.5,
    }
}

/// Estimate task complexity for zero tokens.
pub fn complexity_of(input: &ComplexityInput<'_>) -> ComplexityResult {
    let title = input.title;
    let words = title.split_whitespace().count();

    let (w_size, size_val, scale_rest, size_label) = match input.est_tokens.filter(|&t| t > 0) {
        Some(tokens) => {
            let val = log_scale(tokens as f64, 5_000.0, 500_000.0);
            let rest_sum = 0.24 + 0.14 + 0.08 + 0.05 + 0.08 + 0.05;
            (0.70, val, (1.0 - 0.70) / rest_sum, format!("est ~{}k tokens", (tokens as f64 / 1000.0).round() as i64))
        }
        None => {
            let val = log_scale(words as f64, 5.0, 150.0);
            (0.36, val, 1.0, format!("{words} words"))
        }
    };

    let has_fence = title.contains("```");
    let has_path = has_file_path(title);
    let items = list_item_count(title);
    let has_list = items >= 1;
    let lower = title.to_ascii_lowercase();
    let has_acceptance = items >= 3
        || lower.contains("acceptance criteria")
        || lower.contains("done when");
    let structure_val = (if has_fence { 0.25 } else { 0.0 })
        + (if has_path { 0.25 } else { 0.0 })
        + (if has_list { 0.25 } else { 0.0 })
        + (if has_acceptance { 0.25 } else { 0.0 });
    let w_structure = 0.24 * scale_rest;

    let verb_val = verb_signal(title);
    let w_verb = 0.14 * scale_rest;

    let needs_val = (input.needs_count.min(3) as f64) / 3.0;
    let w_needs = 0.08 * scale_rest;

    let att_val = (input.attachment_count.min(5) as f64) / 5.0;
    let w_att = 0.05 * scale_rest;

    let fan_val = (input.fan_out.min(3) as f64) / 3.0;
    let w_fan = 0.08 * scale_rest;

    let is_plan_like = matches!(input.kind, "plan" | "debate");
    let kind_val = if is_plan_like { 1.0 } else { 0.0 };
    let w_kind = 0.05 * scale_rest;

    let mut score = w_size * size_val
        + w_structure * structure_val
        + w_verb * verb_val
        + w_needs * needs_val
        + w_att * att_val
        + w_fan * fan_val
        + w_kind * kind_val;

    // `plan` and `debate` organizer tasks never score `low`, however thin the prompt.
    if is_plan_like && score < LOW_UPPER {
        score = LOW_UPPER;
    }

    score = score.clamp(0.0, 1.0);
    let band = if score < LOW_UPPER {
        ComplexityBand::Low
    } else if score < MEDIUM_UPPER {
        ComplexityBand::Medium
    } else {
        ComplexityBand::High
    };

    let mut contribs: Vec<(f64, String)> = vec![
        (w_size * size_val, size_label),
        (w_structure * structure_val, "structured prompt".to_string()),
        (w_verb * verb_val, if verb_val > 0.75 { "complex verb".to_string() } else if verb_val < 0.25 { "small-change verb".to_string() } else { "neutral verb".to_string() }),
    ];
    if input.needs_count > 0 {
        contribs.push((w_needs * needs_val, format!("{} capability need(s)", input.needs_count)));
    }
    if input.attachment_count > 0 {
        contribs.push((w_att * att_val, format!("{} attachment(s)", input.attachment_count)));
    }
    if input.fan_out > 0 {
        contribs.push((w_fan * fan_val, format!("{} dependent(s)", input.fan_out)));
    }
    if is_plan_like {
        let label = if input.kind == "debate" {
            "debate task"
        } else {
            "plan task"
        };
        contribs.push((w_kind * kind_val, label.to_string()));
    }
    contribs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let top: Vec<String> = contribs
        .into_iter()
        .filter(|(c, _)| *c > 0.01)
        .take(3)
        .map(|(_, label)| label)
        .collect();
    let basis = if top.is_empty() {
        "short prompt".to_string()
    } else {
        top.join(", ")
    };

    ComplexityResult { score, band, basis }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_typo_prompt_scores_low() {
        let res = complexity_of(&ComplexityInput {
            title: "Fix typo in README",
            kind: "work",
            ..Default::default()
        });
        assert_eq!(res.band, ComplexityBand::Low, "got {res:?}");
    }

    #[test]
    fn plan_task_never_scores_low() {
        let res = complexity_of(&ComplexityInput {
            title: "Plan it",
            kind: "plan",
            ..Default::default()
        });
        assert!(res.score >= LOW_UPPER);
        assert_ne!(res.band, ComplexityBand::Low);
    }

    #[test]
    fn debate_organizer_never_scores_low() {
        let work = complexity_of(&ComplexityInput {
            title: "Debate it",
            kind: "work",
            ..Default::default()
        });
        assert_eq!(work.band, ComplexityBand::Low);

        let debate = complexity_of(&ComplexityInput {
            title: "Debate it",
            kind: "debate",
            ..Default::default()
        });
        assert!(debate.score >= LOW_UPPER);
        assert_ne!(debate.band, ComplexityBand::Low);
        assert!(debate.basis.contains("debate task"), "got {}", debate.basis);
    }

    #[test]
    fn rich_architectural_prompt_scores_high() {
        let prompt = "Architect and refactor the entire scheduler pipeline across crates/warmstart-scheduler/src/scheduler.rs \
and crates/warmstart-daemon/src/scheduler_loop.rs to handle multi-pool fallback, prepaid credits, and pace curves. \
Include thorough regression tests and verify every invariant holds across restart recovery.\n\
```rust\nfn plan_tick() {}\n```\n\
- Step 1: design data model\n- Step 2: migrate callers\n- Step 3: add integration tests\n\
Acceptance criteria: all workspace suites green and zero deadlocks.";
        let res = complexity_of(&ComplexityInput {
            title: prompt,
            kind: "work",
            needs_count: 2,
            attachment_count: 2,
            fan_out: 3,
            ..Default::default()
        });
        assert_eq!(res.band, ComplexityBand::High, "got {res:?}");
    }

    #[test]
    fn est_tokens_outranks_short_prompt_text() {
        let res = complexity_of(&ComplexityInput {
            title: "Rewrite it",
            kind: "work",
            est_tokens: Some(450_000),
            ..Default::default()
        });
        assert_eq!(res.band, ComplexityBand::High, "got {res:?}");
        assert!(res.basis.contains("450k tokens"));
    }
}
