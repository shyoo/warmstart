//! Adapter-neutral, deterministic ordering for model IDs across listed, discovered, and dynamic pools.
//!
//! Ported from `src/shared/modelsort.ts`.

use std::cmp::Ordering;
use std::collections::HashMap;

fn variant_tier_priority(token: &str) -> Option<usize> {
    if token.eq_ignore_ascii_case("opus") {
        Some(0)
    } else if token.eq_ignore_ascii_case("sonnet") {
        Some(1)
    } else if token.eq_ignore_ascii_case("haiku") {
        Some(2)
    } else {
        None
    }
}

const VARIANT_TIER_DEFAULT: usize = 3;

#[derive(Debug)]
struct ParsedModelId<'a> {
    id: &'a str,
    family: String,
    version: Vec<u32>,
    tier_rank: usize,
}

/// Extract the normalized family prefix (first colon/hyphen segment lowercased).
pub fn model_family(id: &str) -> String {
    if let Some(colon) = id.find(':') {
        if colon > 0 {
            return id[..colon].to_lowercase();
        }
    }
    if let Some(hyphen) = id.find('-') {
        if hyphen > 0 {
            return id[..hyphen].to_lowercase();
        }
    }
    id.to_lowercase()
}

fn split_remainder<'a>(id: &'a str, family: &str) -> Vec<&'a str> {
    let lower = id.to_lowercase();
    let prefix_match = lower
        .strip_prefix(family)
        .and_then(|rest| rest.strip_prefix(':').or_else(|| rest.strip_prefix('-')));
    if prefix_match.is_some() {
        // `family` came from `id[..sep]` lowercased, so byte length after `sep` matches `id` for ASCII;
        // find the actual separator in `id` to stay UTF-8 safe.
        if let Some(colon) = id.find(':') {
            if colon > 0 && id[..colon].to_lowercase() == family {
                return id[colon + 1..].split('-').filter(|s| !s.is_empty()).collect();
            }
        }
        if let Some(hyphen) = id.find('-') {
            if hyphen > 0 && id[..hyphen].to_lowercase() == family {
                return id[hyphen + 1..].split('-').filter(|s| !s.is_empty()).collect();
            }
        }
    }
    vec![]
}

fn is_dotted_number(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut parts = s.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(second) = parts.next() {
        if second.is_empty() || !second.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn parse_version_tokens(tokens: &[&str]) -> Vec<u32> {
    for (i, token) in tokens.iter().enumerate() {
        if !is_dotted_number(token) {
            continue;
        }
        let mut parts: Vec<u32> = token
            .split('.')
            .filter_map(|p| p.parse::<u32>().ok())
            .collect();
        let Some(&first) = parts.first() else {
            continue;
        };
        if first >= 1000 {
            continue;
        }
        if parts.len() == 1 {
            if let Some(next) = tokens.get(i + 1) {
                if (1..=2).contains(&next.len()) && next.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(minor) = next.parse::<u32>() {
                        parts.push(minor);
                    }
                }
            }
        }
        return parts;
    }
    vec![]
}

fn variant_tier_rank(tokens: &[&str]) -> usize {
    for token in tokens {
        if let Some(rank) = variant_tier_priority(token) {
            return rank;
        }
    }
    VARIANT_TIER_DEFAULT
}

fn parse_model_id<'a>(id: &'a str) -> ParsedModelId<'a> {
    let family = model_family(id);
    let tokens = split_remainder(id, &family);
    ParsedModelId {
        id,
        family,
        version: parse_version_tokens(&tokens),
        tier_rank: variant_tier_rank(&tokens),
    }
}

fn compare_versions_desc(a: &[u32], b: &[u32]) -> Ordering {
    let a_has = !a.is_empty();
    let b_has = !b.is_empty();
    if a_has != b_has {
        return if a_has { Ordering::Less } else { Ordering::Greater };
    }
    if !a_has {
        return Ordering::Equal;
    }
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        if av != bv {
            return bv.cmp(&av);
        }
    }
    Ordering::Equal
}

/// Natural alphabetical + numeric comparison approximating `a.localeCompare(b, 'en', { numeric: true })`.
fn compare_en_numeric(a: &str, b: &str) -> Ordering {
    #[derive(Clone, Copy)]
    enum Token<'a> {
        Num(&'a str),
        Char(char),
    }

    fn tokenize(s: &str) -> Vec<Token<'_>> {
        let mut tokens = Vec::new();
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < s.len() {
            if bytes[i].is_ascii_digit() {
                let start = i;
                while i < s.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                tokens.push(Token::Num(&s[start..i]));
            } else {
                let ch = s[i..].chars().next().unwrap();
                tokens.push(Token::Char(ch));
                i += ch.len_utf8();
            }
        }
        tokens
    }

    fn char_primary_class(ch: char) -> (u8, u32) {
        if !ch.is_alphanumeric() {
            // Punctuation/symbols sort before letters/digits in UCA `en`; keep ASCII punctuation order.
            (0, ch as u32)
        } else {
            // Letters sorted case-insensitively at primary level.
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            (2, lower as u32)
        }
    }

    let ta = tokenize(a);
    let tb = tokenize(b);

    // Primary level: numeric segments as numbers, chars case-insensitively.
    for (xa, xb) in ta.iter().zip(tb.iter()) {
        let ord = match (xa, xb) {
            (Token::Num(na), Token::Num(nb)) => {
                let sa = na.trim_start_matches('0');
                let sb = nb.trim_start_matches('0');
                sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb))
            }
            (Token::Num(_), Token::Char(cb)) => {
                let (cls, _) = char_primary_class(*cb);
                1u8.cmp(&cls)
            }
            (Token::Char(ca), Token::Num(_)) => {
                let (cls, _) = char_primary_class(*ca);
                cls.cmp(&1u8)
            }
            (Token::Char(ca), Token::Char(cb)) => {
                char_primary_class(*ca).cmp(&char_primary_class(*cb))
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }

    let len_ord = ta.len().cmp(&tb.len());
    if len_ord != Ordering::Equal {
        return len_ord;
    }

    // Tertiary tiebreak: lowercase before uppercase (matching ICU 'en' default caseFirst: lower).
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            let a_upper = ca.is_uppercase();
            let b_upper = cb.is_uppercase();
            if a_upper != b_upper {
                return a_upper.cmp(&b_upper);
            }
            return ca.cmp(&cb);
        }
    }
    a.len().cmp(&b.len())
}

/// Sort model IDs cleanly by family order, version descending (versioned before versionless),
/// capability tier rank (`opus` > `sonnet` > `haiku` when present), and natural alphabetical order.
pub fn sort_model_ids(ids: &[String], preferred_family_order: Option<&[String]>) -> Vec<String> {
    if ids.len() <= 1 {
        return ids.to_vec();
    }

    let mut family_rank: HashMap<String, usize> = HashMap::new();
    if let Some(preferred) = preferred_family_order {
        for entry in preferred {
            let fam = model_family(entry);
            let next_rank = family_rank.len();
            family_rank.entry(fam).or_insert(next_rank);
        }
    }
    for id in ids {
        let fam = model_family(id);
        let next_rank = family_rank.len();
        family_rank.entry(fam).or_insert(next_rank);
    }

    let mut entries: Vec<(ParsedModelId<'_>, usize)> = ids
        .iter()
        .enumerate()
        .map(|(idx, id)| (parse_model_id(id), idx))
        .collect();

    entries.sort_by(|a, b| {
        let fa = family_rank.get(&a.0.family).copied().unwrap_or(0);
        let fb = family_rank.get(&b.0.family).copied().unwrap_or(0);
        fa.cmp(&fb)
            .then_with(|| compare_versions_desc(&a.0.version, &b.0.version))
            .then_with(|| a.0.tier_rank.cmp(&b.0.tier_rank))
            .then_with(|| compare_en_numeric(a.0.id, b.0.id))
            .then_with(|| a.1.cmp(&b.1))
    });

    entries.into_iter().map(|(p, _)| p.id.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn extracts_normalized_family_prefixes() {
        assert_eq!(model_family("gemini-4-argon"), "gemini");
        assert_eq!(model_family("claude-opus-5-5"), "claude");
        assert_eq!(model_family("gpt-6.1-sol"), "gpt");
        assert_eq!(model_family("gpt-oss-120b"), "gpt");
        assert_eq!(model_family("muse-spark-1.3"), "muse");
        assert_eq!(model_family("local-llm:Qwen3-Coder.gguf"), "local-llm");
    }

    #[test]
    fn groups_antigravity_listed_and_discovered_models() {
        let unsorted = s(&[
            "gemini-4-hydrogen",
            "gemini-4-argon",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "gemini-3.8-flash",
            "gpt-oss-120b",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-pro-orchestrator",
        ]);
        assert_eq!(
            sort_model_ids(&unsorted, None),
            s(&[
                "gemini-4-argon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-4-neon",
                "gemini-3.8-flash",
                "gemini-pro-orchestrator",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "gpt-oss-120b",
            ])
        );
    }

    #[test]
    fn respects_preferred_family_order() {
        let mixed = s(&[
            "gpt-oss-120b",
            "claude-opus-5-5",
            "gemini-4-hydrogen",
            "gemini-4-neon",
        ]);
        assert_eq!(
            sort_model_ids(&mixed, None),
            s(&[
                "gpt-oss-120b",
                "claude-opus-5-5",
                "gemini-4-hydrogen",
                "gemini-4-neon",
            ])
        );
        assert_eq!(
            sort_model_ids(&mixed, Some(&s(&["gemini", "claude", "gpt"]))),
            s(&[
                "gemini-4-hydrogen",
                "gemini-4-neon",
                "claude-opus-5-5",
                "gpt-oss-120b",
            ])
        );
    }

    #[test]
    fn orders_claude_codex_muse_and_local_llm() {
        let claude = s(&[
            "claude-haiku-4-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
            "claude-opus-5",
            "claude-opus-5-5",
        ]);
        assert_eq!(
            sort_model_ids(&claude, None),
            s(&[
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-opus-5",
                "claude-sonnet-5",
                "claude-haiku-4-5",
            ])
        );

        let codex = s(&[
            "gpt-oss-240b",
            "gpt-5.6-luna",
            "gpt-6-sol",
            "gpt-6.1-terra",
            "gpt-oss-120b",
            "gpt-6.1-sol",
            "gpt-5.5",
        ]);
        assert_eq!(
            sort_model_ids(&codex, None),
            s(&[
                "gpt-6.1-sol",
                "gpt-6.1-terra",
                "gpt-6-sol",
                "gpt-5.6-luna",
                "gpt-5.5",
                "gpt-oss-120b",
                "gpt-oss-240b",
            ])
        );

        let local = s(&[
            "local-llm:Qwen3.8-27B.gguf",
            "local-llm:Qwen3-Coder.gguf",
            "local-llm:Llama3-70B.gguf",
        ]);
        assert_eq!(
            sort_model_ids(&local, None),
            s(&[
                "local-llm:Llama3-70B.gguf",
                "local-llm:Qwen3-Coder.gguf",
                "local-llm:Qwen3.8-27B.gguf",
            ])
        );

        assert_eq!(
            sort_model_ids(
                &s(&["muse-spark-1.2", "muse-spark-1.3-contributor", "muse-spark-1.3"]),
                None
            ),
            s(&["muse-spark-1.3", "muse-spark-1.3-contributor", "muse-spark-1.2"])
        );
    }
}
