//! The CLIs' own machine-readable stream records, as Warmstart events.
//!
//! Mirrors `src/daemon/stream.ts` (v0.3.18). There is no shared stream-json format — the CLIs
//! disagree on the envelope key, the terminal record, where text lives and whether usage appears —
//! so each adapter supplies its own [`StreamDecoder`], and nothing downstream asks which one it is.
//!
//! ⛔ This is not terminal parsing. Every input here is a CLI's declared JSONL protocol; nothing
//! reads a rendered screen.

use std::collections::VecDeque;

use serde::Serialize;
use serde_json::{Map, Value};
use warmstart_protocol::QuotaWindow;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitInfo {
    /// `allowed`, `allowed_warning` or `rejected` as measured; open to new values.
    pub status: String,
    pub resets_at: Option<i64>,
    pub rate_limit_type: String,
    pub overage_status: Option<String>,
    pub is_using_overage: Option<bool>,
    pub overage_resets_at: Option<i64>,
    /// `None` (not reported) is different from empty: leave the existing reading alone.
    pub windows: Option<Vec<QuotaWindow>>,
}

/// Tokens a turn spent, as the CLI reports them. Cumulative for the turn — replace, never add.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamUsage {
    pub input: u64,
    pub output: u64,
    pub thinking: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundTask {
    pub id: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamEvent {
    RateLimit { info: RateLimitInfo },
    /// The terminal record. `is_error` is the vendor's own verdict on the turn.
    Result {
        text: Option<String>,
        cost_usd: Option<f64>,
        is_error: bool,
        terminal_reason: Option<String>,
    },
    AssistantText { text: String, streamed: bool },
    AssistantDelta { text: String },
    ToolUse { name: String, summary: String, detail: Option<String> },
    Thinking { tokens: u64, start: bool },
    Usage { usage: StreamUsage, r#final: bool },
    TurnStatus { category: String, detail: Option<String>, needs_action: Option<String> },
    Init { session_id: Option<String>, model: Option<String>, permission_mode: Option<String> },
    BackgroundTasks { tasks: Vec<BackgroundTask> },
    Compact { pre_tokens: Option<u64>, duration_ms: Option<u64>, trigger: Option<String> },
    Other { r#type: String },
}

impl StreamEvent {
    pub fn other(t: &str) -> Self {
        StreamEvent::Other { r#type: t.to_string() }
    }

    pub fn text(text: impl Into<String>) -> Self {
        StreamEvent::AssistantText { text: text.into(), streamed: false }
    }
}

/// What the session asked for, which can change what a record means.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeOptions {
    /// The session was spawned asking for partial output, and the adapter declared it could.
    pub partial_messages: bool,
}

/// One CLI's records → events. Stateful per stream (Codex and Antigravity need memory across records).
pub trait StreamDecoder: Send {
    fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent>;
}

/// Bytes arrive in arbitrary chunks; a record is only real once its newline has.
///
/// Non-JSON lines are normal chatter (`Reading prompt from stdin...`) and go to a bounded noise
/// tail rather than being dropped, because a CLI's last stderr-ish sentence is often the whole
/// diagnosis.
pub struct StreamParser {
    buffer: String,
    decoder: Box<dyn StreamDecoder>,
    noise: VecDeque<String>,
    noise_limit: usize,
}

/// A line longer than this with no newline is pathological and is discarded.
pub const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

impl StreamParser {
    pub fn new(decoder: Box<dyn StreamDecoder>) -> Self {
        Self { buffer: String::new(), decoder, noise: VecDeque::new(), noise_limit: 50 }
    }

    pub fn push(&mut self, chunk: &str) -> Vec<StreamEvent> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(nl) = self.buffer.find('\n') {
            let line: String = self.buffer[..nl].trim().to_string();
            self.buffer.drain(..=nl);
            if !line.starts_with('{') {
                if !line.is_empty() {
                    self.note_noise(line);
                }
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(Value::Object(record)) => events.extend(self.decoder.decode(&record)),
                // A truncated envelope is how a CLI dying mid-write looks: keep it.
                _ => self.note_noise(line),
            }
        }
        if self.buffer.len() > MAX_PENDING_BYTES {
            self.buffer.clear();
        }
        events
    }

    /// The most recent non-record lines, oldest first.
    pub fn noise(&self) -> impl Iterator<Item = &str> {
        self.noise.iter().map(String::as_str)
    }

    fn note_noise(&mut self, line: String) {
        if self.noise.len() == self.noise_limit {
            self.noise.pop_front();
        }
        self.noise.push_back(line);
    }
}

/// What a tool-less judgment turn actually answered.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnReply {
    /// A clean terminal record: validate this text against the closed answer set.
    Answer(String),
    /// ⛔ The vendor marked the turn as errored. Whatever sits where the answer goes is the
    /// vendor's own (often JSON) error, and validating it as an answer would blame the prompt.
    VendorError { reason: Option<String>, terminal_reason: Option<String> },
    /// The stream ended with no terminal record at all.
    NoResult,
}

impl TurnReply {
    pub fn is_vendor_error(&self) -> bool {
        matches!(self, TurnReply::VendorError { .. })
    }
}

/// Read a finished turn's events into a [`TurnReply`], checking `is_error` **before** the text.
pub fn turn_reply(events: &[StreamEvent]) -> TurnReply {
    let last = events.iter().rev().find_map(|e| match e {
        StreamEvent::Result { text, is_error, terminal_reason, .. } => {
            Some((text.clone(), *is_error, terminal_reason.clone()))
        }
        _ => None,
    });
    match last {
        None => TurnReply::NoResult,
        Some((text, true, terminal_reason)) => TurnReply::VendorError { reason: text, terminal_reason },
        Some((Some(text), false, _)) => TurnReply::Answer(text),
        Some((None, false, _)) => {
            // A clean result with no text: fall back to the prose the turn wrote.
            let prose: String = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::AssistantText { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            TurnReply::Answer(prose)
        }
    }
}

// ---------------------------------------------------------------------------- shared helpers

pub(crate) fn str_of<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str)
}

/// A non-blank string field, trimmed.
pub(crate) fn nonblank<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    str_of(m, key).map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn obj<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    m.get(key).and_then(Value::as_object)
}

/// A finite non-negative number, or zero.
pub(crate) fn num(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f as u64)
        .unwrap_or(0)
}

/// A tool call as one line, in the bracketed vocabulary `activity.proseOf` skips.
pub fn tool_line(label: &str, detail: Option<&str>) -> String {
    let collapsed = detail.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        format!("[{label}]")
    } else {
        format!("[{label}: {collapsed}]")
    }
}

/// Concatenate an Anthropic-shaped message's text blocks.
pub(crate) fn text_blocks(message: Option<&Value>) -> String {
    let Some(m) = message.and_then(Value::as_object) else { return String::new() };
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(Value::as_object)
            .filter(|b| str_of(b, "type") == Some("text"))
            .filter_map(|b| str_of(b, "text"))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// The tool calls in an Anthropic-shaped message, in order, as `(name, input)`.
pub(crate) fn tool_blocks(message: Option<&Value>) -> Vec<(String, Map<String, Value>)> {
    let Some(content) = message.and_then(Value::as_object).and_then(|m| m.get("content")).and_then(Value::as_array)
    else {
        return Vec::new();
    };
    content
        .iter()
        .filter_map(Value::as_object)
        .filter(|b| str_of(b, "type") == Some("tool_use"))
        .filter_map(|b| {
            let name = str_of(b, "name").filter(|n| !n.is_empty())?;
            Some((name.to_string(), obj(b, "input").cloned().unwrap_or_default()))
        })
        .collect()
}

pub(crate) fn one_or_many(events: Vec<StreamEvent>, fallback_type: &str) -> Vec<StreamEvent> {
    if events.is_empty() {
        vec![StreamEvent::other(fallback_type)]
    } else {
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl StreamDecoder for Echo {
        fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent> {
            vec![StreamEvent::other(str_of(record, "type").unwrap_or(""))]
        }
    }

    #[test]
    fn parser_buffers_partial_lines_and_keeps_noise() {
        let mut p = StreamParser::new(Box::new(Echo));
        assert!(p.push("Reading prompt from stdin...\n{\"type\":\"a\"").is_empty());
        let events = p.push("}\n{not json}\n\n{\"type\":\"b\"}\n");
        assert_eq!(events, vec![StreamEvent::other("a"), StreamEvent::other("b")]);
        let noise: Vec<&str> = p.noise().collect();
        assert_eq!(noise, vec!["Reading prompt from stdin...", "{not json}"]);
    }

    #[test]
    fn parser_bounds_noise_and_pending_buffer() {
        let mut p = StreamParser::new(Box::new(Echo));
        for i in 0..80 {
            p.push(&format!("line {i}\n"));
        }
        assert_eq!(p.noise().count(), 50);
        assert_eq!(p.noise().next(), Some("line 30"));
        p.push(&"x".repeat(MAX_PENDING_BYTES + 1));
        assert!(p.push("\n").is_empty());
    }

    #[test]
    fn turn_reply_checks_is_error_before_text() {
        let errored = vec![StreamEvent::Result {
            text: Some(r#"{"type":"error","error":{"type":"overloaded_error"}}"#.into()),
            cost_usd: None,
            is_error: true,
            terminal_reason: Some("error".into()),
        }];
        let reply = turn_reply(&errored);
        assert!(reply.is_vendor_error());
        assert!(matches!(reply, TurnReply::VendorError { reason: Some(r), .. } if r.contains("overloaded")));

        let ok = vec![
            StreamEvent::text("thinking aloud"),
            StreamEvent::Result { text: Some("{\"verdict\":\"accept\"}".into()), cost_usd: None, is_error: false, terminal_reason: None },
        ];
        assert_eq!(turn_reply(&ok), TurnReply::Answer("{\"verdict\":\"accept\"}".into()));

        let no_text = vec![
            StreamEvent::text("a"),
            StreamEvent::text("b"),
            StreamEvent::Result { text: None, cost_usd: None, is_error: false, terminal_reason: None },
        ];
        assert_eq!(turn_reply(&no_text), TurnReply::Answer("ab".into()));
        assert_eq!(turn_reply(&[StreamEvent::text("cut off")]), TurnReply::NoResult);
    }

    #[test]
    fn tool_line_collapses_whitespace() {
        assert_eq!(tool_line("run", Some("  git\n  status ")), "[run: git status]");
        assert_eq!(tool_line("Tool", None), "[Tool]");
    }
}
