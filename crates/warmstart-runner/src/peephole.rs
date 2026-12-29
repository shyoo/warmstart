//! In-memory bounded peephole activity ring buffer and closing-reply tracker.
//!
//! Mirrors `src/daemon/activity.ts`:
//! - Never persisted as `TaskMessage` rows in SQLite.
//! - Bounded per task (`DEFAULT_TASK_KEEP = 2_000`) and per run (`DEFAULT_RUN_KEEP = 2_000`).
//! - Caps each line at `MAX_LINE_CHARS` (UTF-8 char-safe) with `…`.
//! - Supports both `Message` framing (settle immediately, preserve paragraph lines) and
//!   `Delta` framing (reassemble streaming fragments without inventing spaces).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

pub const DEFAULT_TASK_KEEP: usize = 2_000;
pub const DEFAULT_RUN_KEEP: usize = 2_000;
pub const MAX_LINE_CHARS: usize = 400;
pub const REPLY_KEEP_CHARS: usize = 64_000;
pub const MAX_TRACKED_TASKS: usize = 64;
pub const MAX_TRACKED_RUNS: usize = 64;
pub const MAX_TRACKED_REPLIES: usize = 32;
pub const MAX_MESSAGE_ANCHORS: usize = 256;

/// How an adapter frames its emitted `assistant_text` events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFraming {
    #[default]
    Message,
    Delta,
}

/// One line in a task or run peephole ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEntry {
    pub text: String,
    pub ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_message_id: Option<i64>,
}

/// Structured `task.activity` event emitted for live watchers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskActivityEvent {
    pub task_id: String,
    pub text: String,
    pub ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub append: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_count: Option<usize>,
}

#[derive(Debug, Default)]
struct Tail {
    lines: VecDeque<ActivityEntry>,
    open: Option<ActivityEntry>,
    evicted: usize,
}

impl Tail {
    fn push_settled(&mut self, entry: ActivityEntry, keep: usize) {
        self.lines.push_back(entry);
        while self.lines.len() > keep {
            if self.lines.pop_front().is_some() {
                self.evicted += 1;
            }
        }
    }

    fn total_count(&self) -> usize {
        self.evicted
            + self.lines.len()
            + usize::from(self.open.as_ref().is_some_and(|o| !o.text.trim().is_empty()))
    }

    fn snapshot(&self) -> Vec<ActivityEntry> {
        let mut out: Vec<ActivityEntry> = self.lines.iter().cloned().collect();
        if let Some(open) = &self.open {
            if !open.text.trim().is_empty() {
                out.push(shown(open));
            }
        }
        out
    }

    fn last_ts(&self) -> Option<i64> {
        if let Some(open) = &self.open {
            if !open.text.trim().is_empty() {
                return Some(open.ts);
            }
        }
        self.lines.back().map(|e| e.ts)
    }
}

#[derive(Debug, Clone)]
struct RunEntry {
    entry: ActivityEntry,
    is_assistant_text: bool,
}

#[derive(Debug, Default)]
struct RunTail {
    lines: VecDeque<RunEntry>,
    open: Option<RunEntry>,
    evicted: usize,
}

impl RunTail {
    fn push_settled(&mut self, entry: ActivityEntry, is_assistant_text: bool, keep: usize) {
        self.lines.push_back(RunEntry {
            entry,
            is_assistant_text,
        });
        while self.lines.len() > keep {
            if self.lines.pop_front().is_some() {
                self.evicted += 1;
            }
        }
    }

    fn snapshot_stripped(&self, strip_trailing_reply: bool) -> Vec<ActivityEntry> {
        let mut out: Vec<(ActivityEntry, bool)> = self
            .lines
            .iter()
            .map(|r| (r.entry.clone(), r.is_assistant_text))
            .collect();
        if let Some(open) = &self.open {
            if !open.entry.text.trim().is_empty() {
                out.push((shown(&open.entry), open.is_assistant_text));
            }
        }
        if strip_trailing_reply {
            strip_trailing_assistant_text(out)
        } else {
            out.into_iter().map(|(e, _)| e).collect()
        }
    }
}

fn strip_trailing_assistant_text(mut entries: Vec<(ActivityEntry, bool)>) -> Vec<ActivityEntry> {
    while entries.last().is_some_and(|(_, is_assistant)| *is_assistant) {
        entries.pop();
    }
    entries.into_iter().map(|(e, _)| e).collect()
}

#[derive(Debug, Default)]
struct ReplyState {
    current: String,
    closed: String,
}

#[derive(Debug)]
struct Inner {
    task_keep: usize,
    run_keep: usize,
    tails: BTreeMap<String, Tail>,
    tail_order: VecDeque<String>,
    run_tails: BTreeMap<String, RunTail>,
    run_tail_order: VecDeque<String>,
    message_anchors: BTreeMap<String, i64>,
    anchor_order: VecDeque<String>,
    replies: BTreeMap<String, ReplyState>,
    reply_order: VecDeque<String>,
}

fn ensure_bounded<'a, V: Default>(
    map: &'a mut BTreeMap<String, V>,
    order: &mut VecDeque<String>,
    key: &str,
    limit: usize,
) -> &'a mut V {
    if !map.contains_key(key) {
        while map.len() >= limit {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            } else {
                break;
            }
        }
        order.push_back(key.to_string());
        map.insert(key.to_string(), V::default());
    }
    map.get_mut(key).expect("entry inserted")
}

fn remove_ordered<V>(
    map: &mut BTreeMap<String, V>,
    order: &mut VecDeque<String>,
    key: &str,
) -> Option<V> {
    let removed = map.remove(key);
    if removed.is_some() {
        if let Some(pos) = order.iter().position(|k| k == key) {
            order.remove(pos);
        }
    }
    removed
}

/// Thread-safe peephole ring buffer keeping recent untrusted agent output in memory only.
#[derive(Debug)]
pub struct PeepholeBuffer {
    inner: Mutex<Inner>,
}

impl Default for PeepholeBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_TASK_KEEP, DEFAULT_RUN_KEEP)
    }
}

impl PeepholeBuffer {
    pub fn new(task_keep: usize, run_keep: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                task_keep: task_keep.max(1),
                run_keep: run_keep.max(1),
                tails: BTreeMap::new(),
                tail_order: VecDeque::new(),
                run_tails: BTreeMap::new(),
                run_tail_order: VecDeque::new(),
                message_anchors: BTreeMap::new(),
                anchor_order: VecDeque::new(),
                replies: BTreeMap::new(),
                reply_order: VecDeque::new(),
            }),
        }
    }

    /// Record agent text for `task_id` (and optionally `run_id`), returning emitted events.
    pub fn note_activity(
        &self,
        task_id: &str,
        text: &str,
        run_id: Option<&str>,
        framing: OutputFraming,
        now_ms: i64,
    ) -> Vec<TaskActivityEvent> {
        self.note_activity_inner(task_id, text, run_id, framing, now_ms, false)
    }

    /// Record assistant prose output for `task_id` (and optionally `run_id`), tagged so
    /// trailing reply lines can be stripped from `runs.activity_json` once posted as a message.
    pub fn note_assistant_activity(
        &self,
        task_id: &str,
        text: &str,
        run_id: Option<&str>,
        framing: OutputFraming,
        now_ms: i64,
    ) -> Vec<TaskActivityEvent> {
        self.note_activity_inner(task_id, text, run_id, framing, now_ms, true)
    }

    fn note_activity_inner(
        &self,
        task_id: &str,
        text: &str,
        run_id: Option<&str>,
        framing: OutputFraming,
        now_ms: i64,
        is_assistant_text: bool,
    ) -> Vec<TaskActivityEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        let task_keep = inner.task_keep;
        let run_keep = inner.run_keep;
        let anchor = inner.message_anchors.get(task_id).copied();
        let mut events = Vec::new();

        if framing == OutputFraming::Message {
            close_open_inner(inner, task_id, run_id, task_keep, run_keep, &mut events);
            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            for raw in normalized.split('\n') {
                let line = collapse_ws(raw);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let entry = ActivityEntry {
                    text: cap_chars(line),
                    ts: now_ms,
                    after_message_id: anchor,
                };
                let task_tail = ensure_bounded(
                    &mut inner.tails,
                    &mut inner.tail_order,
                    task_id,
                    MAX_TRACKED_TASKS,
                );
                task_tail.push_settled(entry.clone(), task_keep);
                let total_count = task_tail.total_count();
                events.push(TaskActivityEvent {
                    task_id: task_id.to_string(),
                    text: entry.text.clone(),
                    ts: entry.ts,
                    after_message_id: entry.after_message_id,
                    append: false,
                    reset: false,
                    total_count: Some(total_count),
                });
                if let Some(rid) = run_id {
                    ensure_bounded(
                        &mut inner.run_tails,
                        &mut inner.run_tail_order,
                        rid,
                        MAX_TRACKED_RUNS,
                    )
                    .push_settled(
                        ActivityEntry {
                            text: entry.text,
                            ts: now_ms,
                            after_message_id: None,
                        },
                        is_assistant_text,
                        run_keep,
                    );
                }
            }
            return events;
        }

        // Delta framing: interior newlines collapse to spaces; only trailing newline closes a line.
        let norm = text.replace("\r\n", "\n").replace('\r', "\n");
        let closed = norm.ends_with('\n');
        let body = if closed {
            &norm[..norm.len() - 1]
        } else {
            &norm
        };
        let flat = body.replace('\n', " ");
        let collapsed = collapse_ws(&flat);

        if closed {
            let line = collapsed.trim();
            if line.is_empty() {
                if let Some(t) = inner.tails.get_mut(task_id) {
                    t.open = None;
                }
                if let Some(rid) = run_id {
                    if let Some(rt) = inner.run_tails.get_mut(rid) {
                        rt.open = None;
                    }
                }
                return events;
            }
            let piece = collapsed.trim_end();
            let task_tail = ensure_bounded(
                &mut inner.tails,
                &mut inner.tail_order,
                task_id,
                MAX_TRACKED_TASKS,
            );
            if let Some(mut open) = task_tail.open.take() {
                let added = join_piece(&open.text, piece);
                open.text = cap_chars(&format!("{}{added}", open.text));
                open.ts = now_ms;
                let s = shown(&open);
                task_tail.push_settled(s.clone(), task_keep);
                let total_count = task_tail.total_count();
                events.push(TaskActivityEvent {
                    task_id: task_id.to_string(),
                    text: s.text,
                    ts: s.ts,
                    after_message_id: s.after_message_id,
                    append: true,
                    reset: false,
                    total_count: Some(total_count),
                });
            } else {
                let entry = ActivityEntry {
                    text: cap_chars(line),
                    ts: now_ms,
                    after_message_id: anchor,
                };
                task_tail.push_settled(entry.clone(), task_keep);
                let total_count = task_tail.total_count();
                events.push(TaskActivityEvent {
                    task_id: task_id.to_string(),
                    text: entry.text,
                    ts: entry.ts,
                    after_message_id: entry.after_message_id,
                    append: false,
                    reset: false,
                    total_count: Some(total_count),
                });
            }
            if let Some(rid) = run_id {
                let run_tail = ensure_bounded(
                    &mut inner.run_tails,
                    &mut inner.run_tail_order,
                    rid,
                    MAX_TRACKED_RUNS,
                );
                if let Some(mut open) = run_tail.open.take() {
                    let added = join_piece(&open.entry.text, piece);
                    open.entry.text = cap_chars(&format!("{}{added}", open.entry.text));
                    open.entry.ts = now_ms;
                    let s = shown(&open.entry);
                    run_tail.push_settled(s, open.is_assistant_text && is_assistant_text, run_keep);
                } else {
                    run_tail.push_settled(
                        ActivityEntry {
                            text: cap_chars(line),
                            ts: now_ms,
                            after_message_id: None,
                        },
                        is_assistant_text,
                        run_keep,
                    );
                }
            }
            return events;
        }

        let piece = if collapsed.trim().is_empty() {
            " "
        } else {
            &collapsed
        };

        let task_tail = ensure_bounded(
            &mut inner.tails,
            &mut inner.tail_order,
            task_id,
            MAX_TRACKED_TASKS,
        );
        if let Some(open) = task_tail.open.as_mut() {
            if !open.text.ends_with('…') {
                let added = join_piece(&open.text, piece);
                if !added.is_empty() {
                    open.text = cap_chars(&format!("{}{added}", open.text));
                    open.ts = now_ms;
                    let s = shown(open);
                    let total_count = task_tail.total_count();
                    events.push(TaskActivityEvent {
                        task_id: task_id.to_string(),
                        text: s.text,
                        ts: s.ts,
                        after_message_id: s.after_message_id,
                        append: true,
                        reset: false,
                        total_count: Some(total_count),
                    });
                }
            }
        } else {
            let start = piece.trim_start();
            if !start.trim().is_empty() {
                let entry = ActivityEntry {
                    text: cap_chars(start),
                    ts: now_ms,
                    after_message_id: anchor,
                };
                let s = shown(&entry);
                task_tail.open = Some(entry);
                let total_count = task_tail.total_count();
                events.push(TaskActivityEvent {
                    task_id: task_id.to_string(),
                    text: s.text,
                    ts: s.ts,
                    after_message_id: s.after_message_id,
                    append: false,
                    reset: false,
                    total_count: Some(total_count),
                });
            }
        }

        if let Some(rid) = run_id {
            let run_tail = ensure_bounded(
                &mut inner.run_tails,
                &mut inner.run_tail_order,
                rid,
                MAX_TRACKED_RUNS,
            );
            if let Some(open) = run_tail.open.as_mut() {
                if !open.entry.text.ends_with('…') {
                    let added = join_piece(&open.entry.text, piece);
                    if !added.is_empty() {
                        open.entry.text = cap_chars(&format!("{}{added}", open.entry.text));
                        open.entry.ts = now_ms;
                    }
                }
                open.is_assistant_text = open.is_assistant_text && is_assistant_text;
            } else {
                let start = piece.trim_start();
                if !start.trim().is_empty() {
                    run_tail.open = Some(RunEntry {
                        entry: ActivityEntry {
                            text: cap_chars(start),
                            ts: now_ms,
                            after_message_id: None,
                        },
                        is_assistant_text,
                    });
                }
            }
        }

        events
    }

    /// Anchor subsequent activity lines after a saved thread message id (monotonic, never regresses).
    pub fn mark_thread_message(&self, task_id: &str, message_id: i64) -> Vec<TaskActivityEvent> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        let task_keep = inner.task_keep;
        let run_keep = inner.run_keep;
        let mut events = Vec::new();
        close_open_inner(inner, task_id, None, task_keep, run_keep, &mut events);
        let prev = inner.message_anchors.get(task_id).copied().unwrap_or(0);
        if message_id >= prev {
            let slot = ensure_bounded(
                &mut inner.message_anchors,
                &mut inner.anchor_order,
                task_id,
                MAX_MESSAGE_ANCHORS,
            );
            *slot = message_id;
        }
        events
    }

    pub fn activity_for(&self, task_id: &str) -> Vec<ActivityEntry> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .tails
            .get(task_id)
            .map(Tail::snapshot)
            .unwrap_or_default()
    }

    pub fn activity_snapshot_for(&self, task_id: &str) -> (Vec<ActivityEntry>, usize) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .tails
            .get(task_id)
            .map(|t| (t.snapshot(), t.total_count()))
            .unwrap_or_default()
    }

    pub fn activity_count_for(&self, task_id: &str) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tails.get(task_id).map(Tail::total_count).unwrap_or(0)
    }

    pub fn last_activity_at(&self, task_id: &str) -> Option<i64> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tails.get(task_id).and_then(Tail::last_ts)
    }

    pub fn last_activity_timestamps(&self) -> BTreeMap<String, i64> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .tails
            .iter()
            .filter_map(|(id, tail)| tail.last_ts().map(|ts| (id.clone(), ts)))
            .collect()
    }

    pub fn run_activity_for(&self, run_id: &str) -> Vec<ActivityEntry> {
        self.run_activity_snapshot_stripped(run_id, false)
    }

    pub fn run_activity_snapshot_stripped(
        &self,
        run_id: &str,
        strip_trailing_reply: bool,
    ) -> Vec<ActivityEntry> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .run_tails
            .get(run_id)
            .map(|t| t.snapshot_stripped(strip_trailing_reply))
            .unwrap_or_default()
    }

    pub fn note_reply_text(&self, run_id: &str, text: &str, framing: OutputFraming) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        let state = ensure_bounded(
            &mut inner.replies,
            &mut inner.reply_order,
            run_id,
            MAX_TRACKED_REPLIES,
        );
        let piece = text.replace("\r\n", "\n").replace('\r', "\n");
        let joined = if framing == OutputFraming::Message
            && !state.current.trim().is_empty()
            && !piece.trim().is_empty()
        {
            format!("{}\n\n{piece}", state.current.trim_end_matches('\n'))
        } else {
            format!("{}{piece}", state.current)
        };
        state.current = tail_chars(&joined, REPLY_KEEP_CHARS);
    }

    pub fn note_reply_boundary(&self, run_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        let state = ensure_bounded(
            &mut inner.replies,
            &mut inner.reply_order,
            run_id,
            MAX_TRACKED_REPLIES,
        );
        state.closed = std::mem::take(&mut state.current);
    }

    pub fn forget_reply(&self, run_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        remove_ordered(&mut inner.replies, &mut inner.reply_order, run_id);
    }

    pub fn closing_reply(&self, run_id: &str) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = inner.replies.get(run_id) else {
            return String::new();
        };
        let cur = state.current.trim();
        if !cur.is_empty() {
            cur.to_string()
        } else {
            state.closed.trim().to_string()
        }
    }

    pub fn consume_run_activity(&self, run_id: &str) -> Vec<ActivityEntry> {
        self.consume_run_activity_stripped(run_id, false)
    }

    /// Drain `run_tails` for `run_id` while leaving `replies` intact until `forget_reply`.
    /// When `strip_trailing_reply` is true, trailing `note_assistant_activity` lines are dropped.
    pub fn consume_run_activity_stripped(
        &self,
        run_id: &str,
        strip_trailing_reply: bool,
    ) -> Vec<ActivityEntry> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        remove_ordered(&mut inner.run_tails, &mut inner.run_tail_order, run_id)
            .map(|t| t.snapshot_stripped(strip_trailing_reply))
            .unwrap_or_default()
    }

    pub fn clear_activity(&self, task_id: &str, now_ms: i64) -> TaskActivityEvent {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        remove_ordered(&mut inner.tails, &mut inner.tail_order, task_id);
        TaskActivityEvent {
            task_id: task_id.to_string(),
            text: String::new(),
            ts: now_ms,
            after_message_id: None,
            append: false,
            reset: true,
            total_count: Some(0),
        }
    }
}

/// Filter out bracketed tool/status/thinking announcements, keeping prose lines only.
pub fn prose_of(entries: &[ActivityEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| e.text.as_str())
        .filter(|t| {
            !t.is_empty()
                && !t.starts_with("[Tool:")
                && !t.starts_with("[run:")
                && !t.starts_with("[search:")
                && !t.starts_with("[find:")
                && !t.starts_with("[list:")
                && !t.starts_with("[fetch:")
                && !t.starts_with("[thinking")
        })
        .map(ToOwned::to_owned)
        .collect()
}

fn close_open_inner(
    inner: &mut Inner,
    task_id: &str,
    run_id: Option<&str>,
    task_keep: usize,
    run_keep: usize,
    events: &mut Vec<TaskActivityEvent>,
) {
    if let Some(task_tail) = inner.tails.get_mut(task_id) {
        if let Some(open) = task_tail.open.take() {
            let s = shown(&open);
            if !s.text.is_empty() {
                task_tail.push_settled(s.clone(), task_keep);
                let total_count = task_tail.total_count();
                events.push(TaskActivityEvent {
                    task_id: task_id.to_string(),
                    text: s.text,
                    ts: s.ts,
                    after_message_id: s.after_message_id,
                    append: true,
                    reset: false,
                    total_count: Some(total_count),
                });
            }
        }
    }
    if let Some(rid) = run_id {
        if let Some(run_tail) = inner.run_tails.get_mut(rid) {
            if let Some(open) = run_tail.open.take() {
                let s = shown(&open.entry);
                if !s.text.is_empty() {
                    run_tail.push_settled(s, open.is_assistant_text, run_keep);
                }
            }
        }
    }
}

fn shown(open: &ActivityEntry) -> ActivityEntry {
    ActivityEntry {
        text: open.text.trim_end().to_string(),
        ts: open.ts,
        after_message_id: open.after_message_id,
    }
}

fn join_piece<'a>(open: &str, piece: &'a str) -> &'a str {
    if open.ends_with(' ') && piece.starts_with(' ') {
        &piece[1..]
    } else {
        piece
    }
}

fn collapse_ws(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if matches!(ch, ' ' | '\t' | '\x0c' | '\x0b') {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn cap_chars(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_LINE_CHARS {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(MAX_LINE_CHARS).collect();
        out.push('…');
        out
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_bounds_lines_and_caps_utf8_safely() {
        let buf = PeepholeBuffer::new(3, 5);
        for i in 0..6 {
            buf.note_activity("t1", &format!("line {i}"), Some("r1"), OutputFraming::Message, i);
        }
        let task_lines = buf.activity_for("t1");
        assert_eq!(task_lines.len(), 3);
        assert_eq!(task_lines[0].text, "line 3");
        assert_eq!(task_lines[2].text, "line 5");

        let long_utf8 = "🦀".repeat(500);
        buf.note_activity("t1", &long_utf8, Some("r1"), OutputFraming::Message, 10);
        let last = buf.activity_for("t1").pop().unwrap();
        assert!(last.text.ends_with('…'));
        assert_eq!(last.text.chars().count(), MAX_LINE_CHARS + 1);
    }

    #[test]
    fn delta_framing_reassembles_without_spurious_spaces() {
        let buf = PeepholeBuffer::default();
        buf.note_activity("t1", "squ", Some("r1"), OutputFraming::Delta, 1);
        buf.note_activity("t1", "ashing ", Some("r1"), OutputFraming::Delta, 2);
        buf.note_activity("t1", " commits\n", Some("r1"), OutputFraming::Delta, 3);
        let lines = buf.activity_for("t1");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "squashing commits");
    }

    #[test]
    fn anchors_prose_filter_closing_reply_and_reset() {
        let buf = PeepholeBuffer::default();
        buf.mark_thread_message("t1", 10);
        // Backwards anchor must be ignored.
        buf.mark_thread_message("t1", 5);
        buf.note_activity("t1", "[thinking…]", Some("r1"), OutputFraming::Message, 1);
        buf.note_activity("t1", "[run: cargo test]", Some("r1"), OutputFraming::Message, 2);
        buf.note_activity("t1", "All tests passed.", Some("r1"), OutputFraming::Message, 3);
        let entries = buf.activity_for("t1");
        assert_eq!(entries[0].after_message_id, Some(10));
        assert_eq!(prose_of(&entries), vec!["All tests passed."]);

        buf.note_reply_text("r1", "First block.", OutputFraming::Message);
        buf.note_reply_boundary("r1");
        assert_eq!(buf.closing_reply("r1"), "First block.");
        buf.note_reply_text("r1", "Final answer.", OutputFraming::Message);
        assert_eq!(buf.closing_reply("r1"), "Final answer.");

        let reset = buf.clear_activity("t1", 99);
        assert!(reset.reset);
        assert!(buf.activity_for("t1").is_empty());
    }

    #[test]
    fn evicts_oldest_tracked_tasks_runs_replies_and_anchors() {
        let buf = PeepholeBuffer::new(2, 2);
        for i in 0..(MAX_TRACKED_TASKS + 4) {
            let tid = format!("task-{i}");
            let rid = format!("run-{i}");
            buf.note_activity(&tid, "hello", Some(&rid), OutputFraming::Message, i as i64);
        }
        assert!(buf.activity_for("task-0").is_empty());
        assert!(!buf.activity_for(&format!("task-{}", MAX_TRACKED_TASKS + 3)).is_empty());
        assert!(buf.run_activity_for("run-0").is_empty());
        assert!(!buf.run_activity_for(&format!("run-{}", MAX_TRACKED_RUNS + 3)).is_empty());

        for i in 0..(MAX_TRACKED_REPLIES + 4) {
            buf.note_reply_text(&format!("rep-{i}"), "body", OutputFraming::Message);
        }
        assert!(buf.closing_reply("rep-0").is_empty());
        assert_eq!(buf.closing_reply(&format!("rep-{}", MAX_TRACKED_REPLIES + 3)), "body");
        buf.forget_reply(&format!("rep-{}", MAX_TRACKED_REPLIES + 3));
        assert!(buf.closing_reply(&format!("rep-{}", MAX_TRACKED_REPLIES + 3)).is_empty());

        for i in 0..(MAX_MESSAGE_ANCHORS + 4) {
            buf.mark_thread_message(&format!("anc-{i}"), i as i64 + 1);
        }
        let inner = buf.inner.lock().unwrap();
        assert_eq!(inner.message_anchors.len(), MAX_MESSAGE_ANCHORS);
        assert!(!inner.message_anchors.contains_key("anc-0"));
        assert_eq!(
            inner.message_anchors.get(&format!("anc-{}", MAX_MESSAGE_ANCHORS + 3)),
            Some(&((MAX_MESSAGE_ANCHORS + 4) as i64))
        );
    }

    #[test]
    fn tracks_last_activity_timestamps_across_framing_and_reset() {
        let buf = PeepholeBuffer::default();
        assert_eq!(buf.last_activity_at("t1"), None);
        assert!(buf.last_activity_timestamps().is_empty());

        buf.note_activity("t1", "first message", Some("r1"), OutputFraming::Message, 100);
        assert_eq!(buf.last_activity_at("t1"), Some(100));

        // Open delta fragment advances last_activity_at even before newline settles it.
        buf.note_activity("t1", "working", Some("r1"), OutputFraming::Delta, 250);
        assert_eq!(buf.last_activity_at("t1"), Some(250));

        // Settling newline advances last_activity_at again.
        buf.note_activity("t1", " now\n", Some("r1"), OutputFraming::Delta, 320);
        assert_eq!(buf.last_activity_at("t1"), Some(320));

        buf.note_activity("t2", "other task", Some("r2"), OutputFraming::Message, 400);
        let all = buf.last_activity_timestamps();
        assert_eq!(all.get("t1"), Some(&320));
        assert_eq!(all.get("t2"), Some(&400));

        buf.clear_activity("t1", 500);
        assert_eq!(buf.last_activity_at("t1"), None);
        assert!(!buf.last_activity_timestamps().contains_key("t1"));
        assert_eq!(buf.last_activity_at("t2"), Some(400));
    }

    #[test]
    fn activity_snapshot_tracks_total_count_across_eviction_delta_and_reset() {
        let buf = PeepholeBuffer::new(3, 5);
        let mut seen_counts = Vec::new();
        for i in 0..6 {
            let evs = buf.note_activity(
                "t1",
                &format!("line {i}"),
                Some("r1"),
                OutputFraming::Message,
                i,
            );
            seen_counts.push(evs[0].total_count);
        }
        assert_eq!(
            seen_counts,
            vec![Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]
        );
        let (lines, total) = buf.activity_snapshot_for("t1");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "line 3");
        assert_eq!(total, 6);
        assert_eq!(buf.activity_count_for("t1"), 6);

        // Delta framing: open -> append -> close newline counts as one step, never double-counted.
        let open = buf.note_activity("t2", "hel", Some("r2"), OutputFraming::Delta, 10);
        assert_eq!(open[0].total_count, Some(1));
        assert_eq!(buf.activity_count_for("t2"), 1);

        let mid = buf.note_activity("t2", "lo ", Some("r2"), OutputFraming::Delta, 11);
        assert_eq!(mid[0].total_count, Some(1));
        assert_eq!(buf.activity_count_for("t2"), 1);

        let close = buf.note_activity("t2", "world\n", Some("r2"), OutputFraming::Delta, 12);
        assert_eq!(close[0].total_count, Some(1));
        assert_eq!(buf.activity_count_for("t2"), 1);

        let open2 = buf.note_activity("t2", "next", Some("r2"), OutputFraming::Delta, 13);
        assert_eq!(open2[0].total_count, Some(2));
        let flushed = buf.mark_thread_message("t2", 42);
        assert_eq!(flushed[0].total_count, Some(2));
        assert_eq!(buf.activity_count_for("t2"), 2);

        let reset = buf.clear_activity("t2", 20);
        assert_eq!(reset.total_count, Some(0));
        assert_eq!(buf.activity_snapshot_for("t2"), (Vec::new(), 0));
    }

    #[test]
    fn default_buffer_retains_more_than_40_steps_for_task_and_run() {
        let buf = PeepholeBuffer::default();
        for i in 0..120 {
            buf.note_activity(
                "t-many",
                &format!("step {i}"),
                Some("r-many"),
                OutputFraming::Message,
                i,
            );
        }
        let (task_lines, total) = buf.activity_snapshot_for("t-many");
        assert_eq!(task_lines.len(), 120);
        assert_eq!(total, 120);
        assert_eq!(task_lines[0].text, "step 0");
        assert_eq!(task_lines[119].text, "step 119");
        assert_eq!(buf.run_activity_for("r-many").len(), 120);
    }

    #[test]
    fn consume_run_activity_preserves_closing_reply_until_forget() {
        let buf = PeepholeBuffer::default();
        buf.note_activity("t1", "[run: cargo test]", Some("r1"), OutputFraming::Message, 1);
        buf.note_reply_text("r1", "Pre-tool report.", OutputFraming::Message);
        buf.note_reply_boundary("r1");

        let consumed = buf.consume_run_activity("r1");
        assert_eq!(consumed.len(), 1);
        assert_eq!(consumed[0].text, "[run: cargo test]");
        assert_eq!(buf.closing_reply("r1"), "Pre-tool report.");

        buf.forget_reply("r1");
        assert!(buf.closing_reply("r1").is_empty());
    }

    #[test]
    fn strip_trailing_assistant_text_keeps_tools_and_pre_tool_narration() {
        let buf = PeepholeBuffer::default();
        buf.note_assistant_activity("t1", "Early narration", Some("r1"), OutputFraming::Message, 1);
        buf.note_activity("t1", "[run: warmstart-agent await_human]", Some("r1"), OutputFraming::Message, 2);
        buf.note_assistant_activity("t1", "# Final Report\nDetails here", Some("r1"), OutputFraming::Message, 3);

        let unstripped = buf.run_activity_snapshot_stripped("r1", false);
        assert_eq!(unstripped.len(), 4);

        let stripped = buf.consume_run_activity_stripped("r1", true);
        let texts: Vec<&str> = stripped.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["Early narration", "[run: warmstart-agent await_human]"]);

        // Pure assistant prose run with no tools strips cleanly to empty.
        buf.note_assistant_activity("t2", "Hello ", Some("r2"), OutputFraming::Delta, 10);
        buf.note_assistant_activity("t2", "world", Some("r2"), OutputFraming::Delta, 11);
        assert!(buf.consume_run_activity_stripped("r2", true).is_empty());
    }
}
