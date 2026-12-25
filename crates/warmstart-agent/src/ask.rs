//! Question normalization matching `src/shared/tasks.ts` and `src/shared/policy.ts`.

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
}

impl QuestionOption {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_string(), Value::String(self.id.clone()));
        obj.insert("label".to_string(), Value::String(self.label.clone()));
        if let Some(ref d) = self.detail {
            obj.insert("detail".to_string(), Value::String(d.clone()));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalisedAsk {
    pub question: String,
    pub header: Option<String>,
    pub kind: &'static str, // "text" | "choice" | "multi"
    pub options: Vec<QuestionOption>,
}

fn contains_word_ci(haystack: &str, phrase: &str) -> bool {
    let h = haystack.to_ascii_lowercase();
    let p = phrase.to_ascii_lowercase();
    let hb = h.as_bytes();
    let pb = p.as_bytes();
    if pb.is_empty() || pb.len() > hb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = h[start..].find(&p) {
        let idx = start + rel;
        let before_ok = idx == 0 || !is_word_byte(hb[idx - 1]);
        let end = idx + pb.len();
        let after_ok = end == hb.len() || !is_word_byte(hb[end]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn strip_tag_ci(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let lower_open = open.to_ascii_lowercase();
    let lower_close = close.to_ascii_lowercase();
    while !rest.is_empty() {
        let lower_rest = rest.to_ascii_lowercase();
        if let Some(pos) = lower_rest.find(&lower_open) {
            let before = &rest[..pos];
            let after_open = &rest[pos + open.len()..];
            let after_open_lower = after_open.to_ascii_lowercase();
            if let Some(end_pos) = after_open_lower.find(&lower_close) {
                let inner = after_open[..end_pos].trim().to_ascii_lowercase();
                let is_tag = matches!(
                    inner.as_str(),
                    "multi" | "multi-select" | "multiselect" | "checkbox" | "checkboxes"
                );
                if is_tag {
                    let trimmed_before = before.trim_end();
                    let after = after_open[end_pos + close.len()..].trim_start();
                    out.push_str(trimmed_before);
                    if !trimmed_before.is_empty() && !after.is_empty() {
                        out.push(' ');
                    }
                    rest = after;
                    continue;
                }
            }
            out.push_str(&rest[..pos + open.len()]);
            rest = after_open;
        } else {
            out.push_str(rest);
            break;
        }
    }
    out.trim().to_string()
}

pub fn clean_question_text(text: &str) -> String {
    let s = strip_tag_ci(text, "[", "]");
    strip_tag_ci(&s, "(", ")")
}

pub fn is_multi_select_question(
    question: &str,
    options: &[QuestionOption],
    header: Option<&str>,
) -> bool {
    if let Some(h) = header {
        for word in ["multi", "multi-select", "multiselect", "checkbox", "checkboxes"] {
            if contains_word_ci(h, word) {
                return true;
            }
        }
    }
    for tag in [
        "[multi]",
        "[multi-select]",
        "[multiselect]",
        "[checkbox]",
        "[checkboxes]",
        "(multi)",
        "(multi-select)",
        "(multiselect)",
        "(multiple)",
        "(checkbox)",
        "(checkboxes)",
        "(select all that apply)",
    ] {
        if contains_ci(question, tag) {
            return true;
        }
    }
    for phrase in [
        "pick everything",
        "select all",
        "choose all",
        "check all",
        "check any",
        "select any",
        "choose any",
        "any number of",
        "all that apply",
        "all of the above",
        "everything that applies",
        "multiple options",
        "more than one option",
        "multiple choices",
    ] {
        if contains_word_ci(question, phrase) {
            return true;
        }
    }
    for opt in options {
        let combined = match &opt.detail {
            Some(d) => format!("{} {d}", opt.label),
            None => opt.label.clone(),
        };
        for phrase in ["select all that apply", "all that apply", "check all", "multiple choices"] {
            if contains_word_ci(&combined, phrase) {
                return true;
            }
        }
    }
    false
}

/// Find `<parameter name="<matches>"><body>(</parameter>|$)`, case-insensitive.
fn parameter_block(text: &str, names: &[&str]) -> Option<(usize, usize, String)> {
    let lower = text.to_ascii_lowercase();
    let mut search = 0;
    while let Some(rel) = lower[search..].find("<parameter") {
        let start = search + rel;
        let after_tag = start + "<parameter".len();
        let ws = lower[after_tag..].trim_start();
        let ws_offset = lower[after_tag..].len() - ws.len();
        if ws_offset == 0 {
            search = after_tag;
            continue;
        }
        let Some(after_name) = ws.strip_prefix("name") else {
            search = after_tag;
            continue;
        };
        let after_name_ws = after_name.trim_start();
        let Some(after_eq) = after_name_ws.strip_prefix('=') else {
            search = after_tag;
            continue;
        };
        let after_eq_ws = after_eq.trim_start();
        let (quote, val_start) = if let Some(s) = after_eq_ws.strip_prefix('"') {
            (Some('"'), s)
        } else if let Some(s) = after_eq_ws.strip_prefix('\'') {
            (Some('\''), s)
        } else {
            (None, after_eq_ws)
        };
        let matched_name = names.iter().find(|n| {
            let nl = n.to_ascii_lowercase();
            if let Some(after_val) = val_start.strip_prefix(&nl) {
                let after_q = match quote {
                    Some(q) => after_val.strip_prefix(q),
                    None => Some(after_val),
                };
                if let Some(tail) = after_q {
                    return tail.trim_start().starts_with('>');
                }
            }
            false
        });
        if matched_name.is_none() {
            search = after_tag;
            continue;
        }
        let gt_rel = lower[start..].find('>')?;
        let body_start = start + gt_rel + 1;
        if let Some(close_rel) = lower[body_start..].find("</parameter>") {
            let body = text[body_start..body_start + close_rel].to_string();
            let end = body_start + close_rel + "</parameter>".len();
            return Some((start, end, body));
        } else {
            let body = text[body_start..].to_string();
            return Some((start, text.len(), body));
        }
    }
    None
}

fn strip_specific_tags(text: &str, prefixes: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    let bytes = text.as_bytes();
    while idx < bytes.len() {
        if bytes[idx] == b'<' {
            let slice = &text[idx..];
            let lower = slice.to_ascii_lowercase();
            let matched = prefixes.iter().any(|p| {
                if let Some(rest) = lower.strip_prefix(p) {
                    rest.is_empty()
                        || matches!(
                            rest.as_bytes()[0],
                            b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'
                        )
                } else {
                    false
                }
            });
            if matched {
                if let Some(gt) = slice.find('>') {
                    idx += gt + 1;
                    continue;
                }
            }
        }
        let ch = text[idx..].chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

pub fn strip_call_syntax(text: &str) -> String {
    let s = strip_specific_tags(
        text,
        &[
            "<parameter",
            "</parameter",
            "<question",
            "</question",
            "<invoke",
            "</invoke",
            "<antml:parameter",
            "</antml:parameter",
            "<antml:invoke",
            "</antml:invoke",
        ],
    );
    // Collapse 3+ consecutive newlines to 2.
    let mut collapsed = String::with_capacity(s.len());
    let mut nl_count = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            nl_count += 1;
            if nl_count <= 2 {
                collapsed.push(ch);
            }
        } else {
            nl_count = 0;
            collapsed.push(ch);
        }
    }
    collapsed.trim().to_string()
}

fn parse_tolerant_json_array(text: &str) -> Option<Vec<Value>> {
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text) {
        return Some(arr);
    }

    if !text.contains('{') {
        let mut values = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                let start = i;
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if closed {
                    if let Ok(v) = serde_json::from_str::<Value>(&text[start..i]) {
                        values.push(v);
                    }
                }
            } else {
                i += 1;
            }
        }
        return if values.is_empty() { None } else { Some(values) };
    }

    for suffix in ["]", "}]", "\"}]"] {
        let candidate = format!("{text}{suffix}");
        if let Ok(Value::Array(mut arr)) = serde_json::from_str::<Value>(&candidate) {
            if !arr.is_empty() {
                arr.pop();
            }
            return Some(arr);
        }
    }
    None
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn parse_option_list(body: &str) -> Vec<QuestionOption> {
    let text = body.trim();
    let mut raw: Vec<Value> = Vec::new();

    if text.starts_with('[') {
        if let Some(arr) = parse_tolerant_json_array(text) {
            raw.extend(arr);
        }
    }

    if raw.is_empty() {
        for line in text.split('\n') {
            let line = line.trim_end_matches('\r').trim();
            if line.is_empty() {
                continue;
            }
            let stripped = strip_bullet_prefix(line);
            let stripped = stripped.trim().trim_end_matches(',').trim();
            let stripped = stripped
                .strip_prefix('"')
                .or_else(|| stripped.strip_prefix('\''))
                .unwrap_or(stripped);
            let stripped = stripped
                .strip_suffix('"')
                .or_else(|| stripped.strip_suffix('\''))
                .unwrap_or(stripped)
                .trim();
            if !stripped.is_empty() {
                raw.push(Value::String(stripped.to_string()));
            }
        }
    }

    let mut options = Vec::new();
    for entry in raw {
        let label = match &entry {
            Value::String(s) => Some(s.as_str()),
            Value::Object(obj) => obj
                .get("label")
                .and_then(Value::as_str)
                .or_else(|| obj.get("text").and_then(Value::as_str)),
            _ => None,
        };
        let Some(label) = label.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let detail = match &entry {
            Value::Object(obj) => obj
                .get("detail")
                .and_then(Value::as_str)
                .or_else(|| obj.get("description").and_then(Value::as_str)),
            _ => None,
        };
        let detail_trimmed = detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(s, 500));
        options.push(QuestionOption {
            id: format!("opt{}", options.len() + 1),
            label: truncate_chars(label.trim(), 200),
            detail: detail_trimmed,
        });
        if options.len() == 8 {
            break;
        }
    }
    options
}

fn strip_bullet_prefix(line: &str) -> &str {
    let mut chars = line.char_indices();
    if let Some((_, first)) = chars.next() {
        if matches!(first, '-' | '*' | '•') {
            return line[first.len_utf8()..].trim_start();
        }
        if first.is_ascii_digit() {
            let mut idx = first.len_utf8();
            while idx < line.len() && line.as_bytes()[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx < line.len() && matches!(line.as_bytes()[idx], b'.' | b')') {
                return line[idx + 1..].trim_start();
            }
        }
    }
    line
}

pub struct EmbeddedParameters {
    pub question: String,
    pub header: Option<String>,
    pub multi_select: Option<bool>,
    pub options: Option<Vec<QuestionOption>>,
}

pub fn extract_embedded_parameters(raw_question: &str) -> EmbeddedParameters {
    let mut question = raw_question.to_string();
    let mut header = None;
    let mut multi_select = None;
    let mut options = None;

    if let Some((start, end, body)) = parameter_block(&question, &["question"]) {
        if !body.trim().is_empty() {
            question = format!("{}{}{}", &question[..start], body, &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = parameter_block(&question, &["header"]) {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            header = Some(trimmed.to_string());
            question = format!("{}{}", &question[..start], &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = parameter_block(
        &question,
        &["multi_select", "multiSelect", "is_multi_select", "multiple"],
    ) {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            multi_select = Some(
                trimmed.eq_ignore_ascii_case("true")
                    || trimmed == "1"
                    || trimmed.eq_ignore_ascii_case("yes"),
            );
            question = format!("{}{}", &question[..start], &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = parameter_block(&question, &["options", "choices"]) {
        if !body.trim().is_empty() {
            let parsed = parse_option_list(&body);
            if !parsed.is_empty() {
                options = Some(parsed);
            }
            question = format!("{}{}", &question[..start], &question[end..])
                .trim()
                .to_string();
        }
    }

    EmbeddedParameters {
        question: strip_call_syntax(&question),
        header,
        multi_select,
        options,
    }
}

pub fn normalise_ask(
    raw_question: &str,
    raw_header: Option<&str>,
    kind: &str,
    supplied_options: Vec<QuestionOption>,
) -> NormalisedAsk {
    let embedded = extract_embedded_parameters(raw_question);
    let question = clean_question_text(&embedded.question);
    let raw_h = raw_header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(embedded.header.as_deref())
        .unwrap_or("");
    let header_clean = strip_call_syntax(raw_h);
    let header = if header_clean.is_empty() {
        None
    } else {
        Some(header_clean)
    };
    let supplied: Vec<QuestionOption> = supplied_options
        .into_iter()
        .filter(|o| !o.label.trim().is_empty())
        .collect();
    let options = if !supplied.is_empty() {
        supplied
    } else {
        embedded.options.unwrap_or_default()
    };
    let multi = kind == "multi"
        || embedded.multi_select == Some(true)
        || is_multi_select_question(&embedded.question, &options, header.as_deref());
    let final_kind = if options.is_empty() {
        "text"
    } else if multi {
        "multi"
    } else {
        "choice"
    };
    NormalisedAsk {
        question,
        header,
        kind: final_kind,
        options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_embedded_parameter_blocks_from_question() {
        let raw = "Which auth method?\n</parameter>\n<parameter name=\"options\">[\"OAuth\", \"Cookies\", \"Magic link\"]";
        let asked = normalise_ask(raw, None, "text", vec![]);
        assert_eq!(asked.question, "Which auth method?");
        assert_eq!(asked.kind, "choice");
        assert_eq!(
            asked.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
            vec!["OAuth", "Cookies", "Magic link"]
        );
    }

    #[test]
    fn detects_multi_select_tags_and_cleans_text() {
        let asked = normalise_ask(
            "Pick features [multi]",
            None,
            "choice",
            vec![
                QuestionOption {
                    id: "opt1".into(),
                    label: "A".into(),
                    detail: None,
                },
                QuestionOption {
                    id: "opt2".into(),
                    label: "B".into(),
                    detail: None,
                },
            ],
        );
        assert_eq!(asked.kind, "multi");
        assert_eq!(asked.question, "Pick features");
    }

    #[test]
    fn parse_option_list_tolerates_truncated_json_and_caps_at_eight() {
        let truncated = r#"["One", "Two", "Thr"#;
        let opts = parse_option_list(truncated);
        assert_eq!(
            opts.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
            vec!["One", "Two"]
        );

        let ten = r#"["1","2","3","4","5","6","7","8","9","10"]"#;
        assert_eq!(parse_option_list(ten).len(), 8);
    }
}
