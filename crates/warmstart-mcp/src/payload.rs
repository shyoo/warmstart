//! Pure MCP payload helpers, question parsing, and leaked-parameter recovery.
//!
//! Mirrors `src/mcp/payload.ts`, `normaliseAsk` (`src/shared/policy.ts`), and question helpers
//! from `src/shared/tasks.ts` at baseline `v0.3.18`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One MCP text content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

/// MCP `tools/call` result envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Vec<ToolContent>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl ToolResult {
    pub fn text(s: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent {
                kind: "text".to_string(),
                text: s.into(),
            }],
            is_error: None,
        }
    }

    pub fn from_value(value: &Value) -> Self {
        let rendered = match value {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        };
        Self::text(rendered)
    }

    pub fn failed(err: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent {
                kind: "text".to_string(),
                text: err.into(),
            }],
            is_error: Some(true),
        }
    }

    pub fn reply(reply: String, ok: bool) -> Self {
        if ok {
            Self::text(reply)
        } else {
            Self::failed(reply)
        }
    }
}

/// One option shown on a question card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Parsed native vendor question (`AskUserQuestion`, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeQuestion {
    pub question: String,
    pub header: Option<String>,
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
}

/// Question kind matching `QuestionKind` in `src/shared/tasks.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionKind {
    Text,
    Choice,
    Multi,
}

impl QuestionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            QuestionKind::Text => "text",
            QuestionKind::Choice => "choice",
            QuestionKind::Multi => "multi",
        }
    }
}

/// Result of [`normalise_ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalisedAsk {
    pub question: String,
    pub header: Option<String>,
    pub kind: QuestionKind,
    pub options: Vec<QuestionOption>,
}

/// Extract the vendor's own question(s) from a permission-hook payload.
///
/// Degrades to an empty `Vec` on anything that does not match; never panics.
pub fn questions_from(input: Option<&Value>) -> Vec<NativeQuestion> {
    let Some(obj) = input.and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(list) = obj.get("questions").and_then(Value::as_array) else {
        return Vec::new();
    };
    if list.is_empty() {
        return Vec::new();
    }

    let mut result = Vec::new();
    for item in list {
        let Some(record) = item.as_object() else {
            continue;
        };
        let Some(raw_question) = record.get("question").and_then(Value::as_str) else {
            continue;
        };
        let explicit_multi = is_true_key(record, "multiSelect")
            || is_true_key(record, "multi_select")
            || is_true_key(record, "is_multi_select")
            || is_true_key(record, "multiple");

        let mut supplied = Vec::new();
        if let Some(raw_options) = record.get("options").and_then(Value::as_array) {
            for (index, entry) in raw_options.iter().enumerate() {
                if let Some(s) = entry.as_str() {
                    supplied.push(QuestionOption {
                        id: format!("opt{}", index + 1),
                        label: s.to_string(),
                        detail: None,
                    });
                    continue;
                }
                let Some(option) = entry.as_object() else {
                    continue;
                };
                let label = option
                    .get("label")
                    .and_then(Value::as_str)
                    .or_else(|| option.get("text").and_then(Value::as_str));
                let Some(label) = label else {
                    continue;
                };
                let id = option
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("opt{}", index + 1));
                let detail = option
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        option
                            .get("detail")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .map(ToString::to_string);
                supplied.push(QuestionOption {
                    id,
                    label: label.to_string(),
                    detail,
                });
            }
        }

        let header = record.get("header").and_then(Value::as_str);
        let initial_kind = if explicit_multi {
            QuestionKind::Multi
        } else if !supplied.is_empty() {
            QuestionKind::Choice
        } else {
            QuestionKind::Text
        };
        let asked = normalise_ask(raw_question, header, initial_kind, supplied);
        result.push(NativeQuestion {
            question: asked.question,
            header: asked.header,
            multi_select: asked.kind == QuestionKind::Multi,
            options: asked.options,
        });
    }
    result
}

fn is_true_key(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool) == Some(true)
}

/// A best-effort one-line rendering of what is about to happen (max 300 chars).
pub fn describe_target(input: Option<&Value>) -> String {
    let Some(obj) = input.and_then(Value::as_object) else {
        return String::new();
    };
    for key in ["command", "file_path", "path", "url", "pattern", "query"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            return truncate_chars(s, 300).to_string();
        }
    }
    String::new()
}

pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Receipt wording after a successful conversation `land_work` call.
pub fn conversation_landing_result_text(
    landed_sha: &str,
    branch: &str,
    target: &str,
    next_branch: &str,
) -> String {
    format!(
        "Landed {landed_sha} from `{branch}` onto {target}. This conversation continues on {next_branch} \u{2014} commit any further work there. The task is not finished; carry on."
    )
}

/// Normalise a question, recovering leaked `<parameter>` blocks and deriving `kind` from options.
pub fn normalise_ask(
    raw_question: &str,
    header: Option<&str>,
    kind: QuestionKind,
    options: Vec<QuestionOption>,
) -> NormalisedAsk {
    let embedded = extract_embedded_parameters(raw_question);
    let question = clean_question_text(&embedded.question);
    let header_src = header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(embedded.header.as_deref())
        .unwrap_or("");
    let cleaned_header = strip_call_syntax(header_src);
    let final_header = if cleaned_header.is_empty() {
        None
    } else {
        Some(cleaned_header)
    };

    let supplied: Vec<QuestionOption> = options
        .into_iter()
        .filter(|o| !o.label.trim().is_empty())
        .collect();
    let final_options = if !supplied.is_empty() {
        supplied
    } else {
        embedded.options.unwrap_or_default()
    };

    let multi = kind == QuestionKind::Multi
        || embedded.multi_select == Some(true)
        || is_multi_select_question(&embedded.question, &final_options, final_header.as_deref());
    let final_kind = if final_options.is_empty() {
        QuestionKind::Text
    } else if multi {
        QuestionKind::Multi
    } else {
        QuestionKind::Choice
    };

    NormalisedAsk {
        question,
        header: final_header,
        kind: final_kind,
        options: final_options,
    }
}

struct EmbeddedParameters {
    question: String,
    header: Option<String>,
    multi_select: Option<bool>,
    options: Option<Vec<QuestionOption>>,
}

fn extract_embedded_parameters(raw_question: &str) -> EmbeddedParameters {
    let mut question = raw_question.to_string();
    let mut header = None;
    let mut multi_select = None;
    let mut options = None;

    if let Some((start, end, body)) = find_parameter_block(&question, &["question"]) {
        if !body.trim().is_empty() {
            question = format!("{}{}{}", &question[..start], body, &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = find_parameter_block(&question, &["header"]) {
        let h = body.trim();
        if !h.is_empty() {
            header = Some(h.to_string());
            question = format!("{}{}", &question[..start], &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = find_parameter_block(
        &question,
        &["multi_select", "multiSelect", "is_multi_select", "multiple"],
    ) {
        let v = body.trim();
        if !v.is_empty() {
            multi_select = Some(
                v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("yes"),
            );
            question = format!("{}{}", &question[..start], &question[end..])
                .trim()
                .to_string();
        }
    }

    if let Some((start, end, body)) = find_parameter_block(&question, &["options", "choices"]) {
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

/// Find `<parameter name="...">...</parameter>` (or unterminated through end of string).
/// Returns `(match_start, match_end, body)`.
fn find_parameter_block(text: &str, names: &[&str]) -> Option<(usize, usize, String)> {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("<parameter") {
        let start = search_from + rel;
        let after_tag = start + "<parameter".len();
        let rest = &lower[after_tag..];
        if !rest
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_whitespace)
        {
            search_from = after_tag;
            continue;
        }
        let ws_len = rest.len() - rest.trim_start().len();
        let after_ws = after_tag + ws_len;
        if !lower[after_ws..].starts_with("name=") {
            search_from = after_tag;
            continue;
        }
        let mut p = after_ws + "name=".len();
        let bytes = lower.as_bytes();
        let quote = if p < bytes.len() && (bytes[p] == b'"' || bytes[p] == b'\'') {
            let q = bytes[p];
            p += 1;
            Some(q)
        } else {
            None
        };
        let mut matched_name = None;
        for name in names {
            let nl = name.to_ascii_lowercase();
            if lower[p..].starts_with(&nl) {
                matched_name = Some(p + nl.len());
                break;
            }
        }
        let Some(after_name) = matched_name else {
            search_from = after_tag;
            continue;
        };
        let mut qpos = after_name;
        if let Some(q) = quote {
            if qpos < bytes.len() && bytes[qpos] == q {
                qpos += 1;
            } else {
                search_from = after_tag;
                continue;
            }
        } else if qpos < bytes.len() && (bytes[qpos] == b'"' || bytes[qpos] == b'\'') {
            qpos += 1;
        }
        while qpos < bytes.len() && bytes[qpos].is_ascii_whitespace() {
            qpos += 1;
        }
        if qpos >= bytes.len() || bytes[qpos] != b'>' {
            search_from = after_tag;
            continue;
        }
        let body_start = qpos + 1;
        let close_tag = "</parameter>";
        let (body_end, match_end) = match lower[body_start..].find(close_tag) {
            Some(rel_close) => {
                let be = body_start + rel_close;
                (be, be + close_tag.len())
            }
            None => (text.len(), text.len()),
        };
        return Some((start, match_end, text[body_start..body_end].to_string()));
    }
    None
}

/// Remove stray tool-call XML tags without deleting prose between them.
pub fn strip_call_syntax(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut i = 0;
    while i < text.len() {
        if bytes[i] == b'<' {
            let slice = &lower[i..];
            let matched_len = match_call_tag(slice);
            if let Some(len) = matched_len {
                i += len;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    // Collapse 3+ consecutive newlines to 2.
    let mut collapsed = String::with_capacity(out.len());
    let mut nl_run = 0usize;
    for ch in out.chars() {
        if ch == '\n' {
            nl_run += 1;
            if nl_run <= 2 {
                collapsed.push(ch);
            }
        } else {
            nl_run = 0;
            collapsed.push(ch);
        }
    }
    collapsed.trim().to_string()
}

fn match_call_tag(lower_slice: &str) -> Option<usize> {
    let rest = lower_slice.strip_prefix('<')?;
    let (is_close, after_slash) = match rest.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let offset = if is_close { 2 } else { 1 };
    if let Some(after_kw) = after_slash.strip_prefix("parameter") {
        if after_kw.starts_with('>') {
            return Some(offset + "parameter>".len());
        }
        if after_kw
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_whitespace)
        {
            let trimmed = after_kw.trim_start();
            if trimmed.starts_with("name=") {
                if let Some(gt) = after_kw.find('>') {
                    return Some(offset + "parameter".len() + gt + 1);
                }
            }
        }
    }
    for kw in ["question", "invoke", "antml:parameter", "antml:invoke"] {
        if after_slash.starts_with(kw) {
            if let Some(gt) = after_slash.find('>') {
                return Some(offset + gt + 1);
            }
        }
    }
    None
}

/// Remove bracketed/parenthesized multi-select tags from question prose.
pub fn clean_question_text(text: &str) -> String {
    let pass1 = strip_wrapped_multi_tag(text, '[', ']');
    let pass2 = strip_wrapped_multi_tag(&pass1, '(', ')');
    pass2.trim().to_string()
}

fn strip_wrapped_multi_tag(text: &str, open: char, close: char) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        if ch == open {
            if let Some(rel_close) = text[byte_idx + ch.len_utf8()..].find(close) {
                let inner_start = byte_idx + ch.len_utf8();
                let inner_end = inner_start + rel_close;
                let inner = text[inner_start..inner_end].to_ascii_lowercase();
                if matches!(
                    inner.as_str(),
                    "multi" | "multi-select" | "multiselect" | "checkbox" | "checkboxes"
                ) {
                    // Trim preceding ASCII whitespace and following ASCII whitespace, emit one space.
                    while out.ends_with(|c: char| c.is_whitespace()) {
                        out.pop();
                    }
                    out.push(' ');
                    let after_byte = inner_end + close.len_utf8();
                    let skip_ws = text[after_byte..]
                        .find(|c: char| !c.is_whitespace())
                        .unwrap_or(text.len() - after_byte);
                    let resume_byte = after_byte + skip_ws;
                    while i < chars.len() && chars[i].0 < resume_byte {
                        i += 1;
                    }
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Detect whether a question asks for multiple selections.
pub fn is_multi_select_question(
    question: &str,
    options: &[QuestionOption],
    header: Option<&str>,
) -> bool {
    if let Some(h) = header {
        let hl = h.to_ascii_lowercase();
        if contains_word_any(
            &hl,
            &["multi", "multi-select", "multiselect", "checkbox", "checkboxes"],
        ) {
            return true;
        }
    }
    let ql = question.to_ascii_lowercase();
    for tag in ["multi", "multi-select", "multiselect", "checkbox", "checkboxes"] {
        if ql.contains(&format!("[{tag}]")) || ql.contains(&format!("({tag})")) {
            return true;
        }
    }
    if ql.contains("(multiple)") || ql.contains("(select all that apply)") {
        return true;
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
        if contains_word_phrase(&ql, phrase) {
            return true;
        }
    }
    for opt in options {
        let combined = format!(
            "{} {}",
            opt.label,
            opt.detail.as_deref().unwrap_or("")
        )
        .to_ascii_lowercase();
        for phrase in [
            "select all that apply",
            "all that apply",
            "check all",
            "multiple choices",
        ] {
            if contains_word_phrase(&combined, phrase) {
                return true;
            }
        }
    }
    false
}

fn contains_word_any(haystack: &str, words: &[&str]) -> bool {
    words.iter().any(|w| contains_word_phrase(haystack, w))
}

fn contains_word_phrase(haystack: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(phrase) {
        let start = from + rel;
        let end = start + phrase.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Parse options from a JSON array (tolerant of truncated tails) or one choice per line.
/// Capped at 8 options; labels truncated to 200 chars, details to 500 chars.
pub fn parse_option_list(body: &str) -> Vec<QuestionOption> {
    let text = body.trim();
    let mut raw: Vec<Value> = Vec::new();

    if text.starts_with('[') {
        if let Some(parsed) = parse_tolerant_json_array(text) {
            raw.extend(parsed);
        }
    }

    if raw.is_empty() {
        for line in text.lines() {
            if let Some(val) = parse_bullet_line(line) {
                raw.push(Value::String(val));
            }
        }
    }

    let mut options = Vec::new();
    for entry in raw {
        let (label, detail) = match &entry {
            Value::String(s) => (Some(s.as_str()), None),
            Value::Object(obj) => {
                let l = obj
                    .get("label")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("text").and_then(Value::as_str));
                let d = obj
                    .get("detail")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("description").and_then(Value::as_str));
                (l, d)
            }
            _ => (None, None),
        };
        let Some(label) = label.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let detail = detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(s, 500).to_string());
        options.push(QuestionOption {
            id: format!("opt{}", options.len() + 1),
            label: truncate_chars(label, 200).to_string(),
            detail,
        });
        if options.len() == 8 {
            break;
        }
    }
    options
}

fn parse_bullet_line(line: &str) -> Option<String> {
    let mut s = line.trim_start_matches([' ', '\t']);
    if let Some(rest) = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('*'))
        .or_else(|| s.strip_prefix('\u{2022}'))
    {
        s = rest;
    } else {
        let digit_count = s.bytes().take_while(u8::is_ascii_digit).count();
        if digit_count > 0
            && s.as_bytes()
                .get(digit_count)
                .is_some_and(|b| *b == b'.' || *b == b')')
        {
            s = &s[digit_count + 1..];
        }
    }
    let s = s.trim_start_matches([' ', '\t']).trim_end();
    let s = s.strip_suffix(',').unwrap_or(s).trim_end();
    let s = s
        .strip_prefix('"')
        .or_else(|| s.strip_prefix('\''))
        .unwrap_or(s);
    let s = s
        .strip_suffix('"')
        .or_else(|| s.strip_suffix('\''))
        .unwrap_or(s);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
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
                    if let Ok(val) = serde_json::from_str::<Value>(&text[start..i]) {
                        values.push(val);
                    }
                }
            } else {
                i += 1;
            }
        }
        return if values.is_empty() {
            None
        } else {
            Some(values)
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn questions_from_reads_vendor_shape_and_aliases() {
        let all = questions_from(Some(&json!({
            "questions": [{
                "question": "Which database?",
                "header": "Storage",
                "options": [
                    { "label": "Postgres", "description": "what we already run" },
                    { "label": "SQLite", "description": "no server to operate" }
                ]
            }]
        })));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].question, "Which database?");
        assert_eq!(all[0].header.as_deref(), Some("Storage"));
        assert!(!all[0].multi_select);
        assert_eq!(
            all[0].options,
            vec![
                QuestionOption {
                    id: "opt1".into(),
                    label: "Postgres".into(),
                    detail: Some("what we already run".into()),
                },
                QuestionOption {
                    id: "opt2".into(),
                    label: "SQLite".into(),
                    detail: Some("no server to operate".into()),
                },
            ]
        );

        for key in ["multiSelect", "multi_select", "is_multi_select", "multiple"] {
            let q = questions_from(Some(&json!({
                "questions": [{ "question": "Which checks?", "options": ["lint", "test"], key: true }]
            })));
            assert!(q[0].multi_select, "expected multi_select for key {key}");
        }

        let alt = questions_from(Some(&json!({
            "questions": [{
                "question": "Which?",
                "options": [
                    { "text": "Alpha", "detail": "first" },
                    { "label": "Beta", "description": "from", "detail": "ours" },
                    { "id": "  keep-me  ", "label": "Gamma" },
                    { "id": "   ", "label": "Delta" },
                    { "nope": 1 },
                    "Epsilon"
                ],
                "multiSelect": false
            }]
        })));
        assert!(!alt[0].multi_select);
        assert_eq!(alt[0].options.len(), 5);
        assert_eq!(alt[0].options[0].label, "Alpha");
        assert_eq!(alt[0].options[0].detail.as_deref(), Some("first"));
        assert_eq!(alt[0].options[1].detail.as_deref(), Some("from"));
        assert_eq!(alt[0].options[2].id, "keep-me");
        assert_eq!(alt[0].options[3].id, "opt4");
        assert_eq!(alt[0].options[4].label, "Epsilon");
    }

    #[test]
    fn questions_from_degrades_without_panicking() {
        for bad in [
            None,
            Some(json!(null)),
            Some(json!("a string")),
            Some(json!(42)),
            Some(json!({})),
            Some(json!({ "questions": null })),
            Some(json!({ "questions": [] })),
            Some(json!({ "questions": "nope" })),
            Some(json!({ "questions": [null, 7, "text"] })),
        ] {
            assert!(questions_from(bad.as_ref()).is_empty());
        }
    }

    #[test]
    fn questions_from_recovers_leaked_parameter_blocks_and_truncated_arrays() {
        let asked = normalise_ask(
            "Which approach?\n<parameter name=\"options\">[\"A - fast\", \"B - safe\", \"C - cut",
            Some("Design"),
            QuestionKind::Text,
            vec![],
        );
        assert_eq!(asked.question, "Which approach?");
        assert_eq!(asked.header.as_deref(), Some("Design"));
        assert_eq!(asked.kind, QuestionKind::Choice);
        assert_eq!(asked.options.len(), 2);
        assert_eq!(asked.options[0].label, "A - fast");
        assert_eq!(asked.options[1].label, "B - safe");

        let obj_truncated = parse_option_list(r#"[{"label":"One"},{"label":"Two"#);
        assert_eq!(obj_truncated.len(), 1);
        assert_eq!(obj_truncated[0].label, "One");

        let bullets = parse_option_list("- Keep both\n- Remove the old one");
        assert_eq!(bullets.len(), 2);
        assert_eq!(bullets[0].label, "Keep both");
        assert_eq!(bullets[1].label, "Remove the old one");

        let multi = normalise_ask("Which features? [multi]", None, QuestionKind::Choice, bullets);
        assert_eq!(multi.question, "Which features?");
        assert_eq!(multi.kind, QuestionKind::Multi);
    }

    #[test]
    fn describe_target_order_and_utf8_truncation() {
        assert_eq!(
            describe_target(Some(&json!({"command": "rm -rf /", "file_path": "a.ts"}))),
            "rm -rf /"
        );
        assert_eq!(
            describe_target(Some(&json!({"file_path": "a.ts", "path": "b.ts"}))),
            "a.ts"
        );
        assert_eq!(describe_target(Some(&json!({"url": "https://ex.com"}))), "https://ex.com");
        assert_eq!(describe_target(Some(&json!({"pattern": "*.rs"}))), "*.rs");
        assert_eq!(describe_target(Some(&json!({"query": "select 1"}))), "select 1");
        assert_eq!(describe_target(Some(&json!({"command": 42}))), "");
        assert_eq!(describe_target(None), "");

        let long_ascii = "x".repeat(1000);
        assert_eq!(describe_target(Some(&json!({"command": long_ascii}))).len(), 300);

        let long_utf8 = "\u{2014}".repeat(500);
        assert_eq!(
            describe_target(Some(&json!({"command": long_utf8})))
                .chars()
                .count(),
            300
        );
    }

    #[test]
    fn tool_result_formatting_and_landing_text() {
        let s = ToolResult::from_value(&json!("Filed as t12."));
        assert_eq!(s.content[0].text, "Filed as t12.");
        assert_eq!(s.is_error, None);

        let o = ToolResult::from_value(&json!({"a": 1}));
        assert_eq!(o.content[0].text, "{\n  \"a\": 1\n}");

        let f = ToolResult::failed("daemon is not running");
        assert_eq!(f.content[0].text, "daemon is not running");
        assert_eq!(f.is_error, Some(true));

        let landed = conversation_landing_result_text("abc12345", "warmstart/t1", "main", "warmstart/t1-2");
        assert_eq!(
            landed,
            "Landed abc12345 from `warmstart/t1` onto main. This conversation continues on warmstart/t1-2 \u{2014} commit any further work there. The task is not finished; carry on."
        );
    }
}
