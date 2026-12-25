//! Model capability classes (tiers): high, med, low.
//!
//! Ported from `src/shared/modelclass.ts`.

pub use warmstart_protocol::ModelClass;

pub const MODEL_CLASSES: [ModelClass; 3] = [ModelClass::High, ModelClass::Med, ModelClass::Low];

pub fn model_class_label(cls: ModelClass) -> &'static str {
    match cls {
        ModelClass::High => "High",
        ModelClass::Med => "Medium",
        ModelClass::Low => "Low",
    }
}

/// Built-in defaults for well-known models across providers.
///
/// Order is preserved from `DEFAULT_MODEL_CLASSES` in `src/shared/modelclass.ts` because
/// prefix matching iterates in insertion order.
pub const DEFAULT_MODEL_CLASSES: &[(&str, ModelClass)] = &[
    // Anthropic Claude
    ("claude-opus-5-5", ModelClass::High),
    ("claude-opus-5", ModelClass::High),
    ("claude-opus-4-8", ModelClass::High),
    ("claude-opus-4-6", ModelClass::High),
    ("claude-sonnet-5-5", ModelClass::Med),
    ("claude-sonnet-5", ModelClass::Med),
    ("claude-sonnet-4-6", ModelClass::Med),
    ("claude-haiku-5-5", ModelClass::Low),
    ("claude-haiku-4-5", ModelClass::Low),
    // OpenAI Codex
    ("gpt-6.3-astra", ModelClass::High),
    ("gpt-6.2-astra", ModelClass::High),
    ("gpt-6.2-sol", ModelClass::High),
    ("gpt-6.1-sol", ModelClass::High),
    ("gpt-6.1-terra", ModelClass::Med),
    ("gpt-6-astra", ModelClass::High),
    ("gpt-6-sol", ModelClass::High),
    ("gpt-6-luna", ModelClass::Low),
    ("gpt-5.6-sol", ModelClass::High),
    ("gpt-5.6-terra", ModelClass::Med),
    ("gpt-5.6-mini", ModelClass::Low),
    ("gpt-5.6-luna", ModelClass::Low),
    ("o1", ModelClass::High),
    ("o3", ModelClass::High),
    // Google Antigravity
    ("gemini-4-hydrogen", ModelClass::High),
    ("gemini-4-hydrogen-high", ModelClass::High),
    ("gemini-4-hydrogen-xhigh", ModelClass::High),
    ("gemini-4-hydrogen-medium", ModelClass::Med),
    ("gemini-4-hydrogen-low", ModelClass::Low),
    ("gemini-4-argon", ModelClass::High),
    ("gemini-3.1-pro", ModelClass::High),
    ("gemini-3.8-flash", ModelClass::Med),
    ("gemini-3.7-flash", ModelClass::Med),
    ("gemini-3.6-flash", ModelClass::Med),
    ("gemini-3.5-flash", ModelClass::Med),
    ("gpt-oss-120b", ModelClass::Med),
    ("gemini-3.8-flash-high", ModelClass::High),
    ("gemini-3.7-flash-high", ModelClass::High),
    ("gemini-3.8-flash-medium", ModelClass::Med),
    ("gemini-3.7-flash-medium", ModelClass::Med),
    ("gemini-3.8-flash-low", ModelClass::Low),
    ("gemini-3.7-flash-low", ModelClass::Low),
    // Meta Muse
    ("meta-codellama-70b", ModelClass::Med),
    // Local LLM / Bridge
    ("qwen3-coder-30b-a3b", ModelClass::Med),
];

/// Determine the default capability class for a model ID using exact matches,
/// prefix matches, or keyword heuristics.
pub fn default_model_class(model_id: Option<&str>) -> ModelClass {
    let Some(id) = model_id else {
        return ModelClass::Med;
    };
    if id.is_empty() {
        return ModelClass::Med;
    }
    let lower = id.to_lowercase();

    for &(key, cls) in DEFAULT_MODEL_CLASSES {
        if lower == key {
            return cls;
        }
    }

    for &(key, cls) in DEFAULT_MODEL_CLASSES {
        if lower.starts_with(key) {
            return cls;
        }
    }

    // Keyword-based heuristics
    if lower.contains("opus")
        || lower.contains("astra")
        || lower.contains("sol")
        || lower.contains("ultra")
        || lower.contains("pro")
        || lower.contains("orchestrator")
        || lower.contains("flash-high")
        || lower.ends_with("-high")
        || lower.ends_with("_high")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
    {
        return ModelClass::High;
    }

    if lower.contains("haiku")
        || lower.contains("mini")
        || lower.contains("lite")
        || lower.contains("nano")
        || lower.contains("flash-low")
        || lower.ends_with("-low")
        || lower.ends_with("_low")
        || lower.contains("small")
    {
        return ModelClass::Low;
    }

    ModelClass::Med
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_default_model_classes_for_known_models() {
        assert_eq!(default_model_class(Some("claude-opus-5-5")), ModelClass::High);
        assert_eq!(default_model_class(Some("claude-opus-5")), ModelClass::High);
        assert_eq!(default_model_class(Some("claude-sonnet-5-5")), ModelClass::Med);
        assert_eq!(default_model_class(Some("claude-sonnet-5")), ModelClass::Med);
        assert_eq!(default_model_class(Some("claude-haiku-5-5")), ModelClass::Low);
        assert_eq!(default_model_class(Some("claude-haiku-4-5")), ModelClass::Low);

        assert_eq!(default_model_class(Some("gpt-6.3-astra")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-6.2-astra")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-6.2-sol")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-6.1-sol")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-6.1-terra")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gpt-6-astra")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-6-sol")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-5.6-sol")), ModelClass::High);
        assert_eq!(default_model_class(Some("gpt-5.6-terra")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gpt-5.6-mini")), ModelClass::Low);

        assert_eq!(default_model_class(Some("gemini-4-hydrogen")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-4-hydrogen-high")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-4-hydrogen-xhigh")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-4-hydrogen-medium")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gemini-4-hydrogen-low")), ModelClass::Low);
        assert_eq!(default_model_class(Some("gemini-4-argon")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-3.1-pro")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-3.8-flash")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gemini-3.7-flash")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gpt-oss-120b")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gemini-3.8-flash-high")), ModelClass::High);
        assert_eq!(default_model_class(Some("gemini-3.8-flash-medium")), ModelClass::Med);
        assert_eq!(default_model_class(Some("gemini-3.8-flash-low")), ModelClass::Low);
    }

    #[test]
    fn uses_heuristics_for_unlisted_and_missing_models() {
        assert_eq!(default_model_class(None), ModelClass::Med);
        assert_eq!(default_model_class(Some("")), ModelClass::Med);
        assert_eq!(default_model_class(Some("custom-opus-v2")), ModelClass::High);
        assert_eq!(default_model_class(Some("custom-model-ultra")), ModelClass::High);
        assert_eq!(default_model_class(Some("llama-3-small-mini")), ModelClass::Low);
        assert_eq!(default_model_class(Some("unknown-balanced-model")), ModelClass::Med);
    }
}
