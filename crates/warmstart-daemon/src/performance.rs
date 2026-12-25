//! Bounded daemon timing/count/size metrics.
//!
//! Mirrors `TimingMetrics` in `src/shared/performance.ts` and `src/daemon/performance.ts`.
//! Percentiles use nearest-rank over the most recent `sample_limit` samples per label.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_SAMPLE_LIMIT: usize = 128;
pub const DEFAULT_LABEL_LIMIT: usize = 512;
const MAX_LABEL_CHARS: usize = 96;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimingRow {
    pub label: String,
    pub count: u64,
    pub pending: u64,
    pub peak_pending: u64,
    pub failures: u64,
    pub bytes: Option<u64>,
    pub samples: usize,
    pub last_at: Option<i64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub max_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceSnapshot {
    pub generated_at: i64,
    pub started_at: i64,
    pub sample_limit: usize,
    pub rows: Vec<TimingRow>,
}

#[derive(Debug)]
struct RowState {
    count: u64,
    pending: u64,
    peak: u64,
    failures: u64,
    bytes: u64,
    byte_measured: bool,
    last_at: Option<i64>,
    values: VecDeque<f64>,
}

impl RowState {
    fn new(sample_limit: usize) -> Self {
        Self {
            count: 0,
            pending: 0,
            peak: 0,
            failures: 0,
            bytes: 0,
            byte_measured: false,
            last_at: None,
            values: VecDeque::with_capacity(sample_limit),
        }
    }
}

#[derive(Debug)]
struct Inner {
    rows: BTreeMap<String, RowState>,
    order: VecDeque<String>,
}

/// Thread-safe bounded timing collector for daemon RPC and event metrics.
#[derive(Debug)]
pub struct TimingMetrics {
    sample_limit: usize,
    label_limit: usize,
    started_at: i64,
    inner: Mutex<Inner>,
}

impl Default for TimingMetrics {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_LIMIT, DEFAULT_LABEL_LIMIT)
    }
}

impl TimingMetrics {
    pub fn new(sample_limit: usize, label_limit: usize) -> Self {
        Self {
            sample_limit: sample_limit.max(1),
            label_limit: label_limit.max(1),
            started_at: now_ms(),
            inner: Mutex::new(Inner {
                rows: BTreeMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn record(&self, label: &str, ms: f64, bytes: Option<u64>, failed: bool) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        let key = truncate_label(label);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let row = ensure_row(&mut inner, &key, self.sample_limit, self.label_limit);
        row.count = row.count.saturating_add(1);
        if failed {
            row.failures = row.failures.saturating_add(1);
        }
        row.last_at = Some(now_ms());
        if let Some(b) = bytes {
            row.bytes = row.bytes.saturating_add(b);
            row.byte_measured = true;
        }
        if row.values.len() >= self.sample_limit {
            row.values.pop_front();
        }
        row.values.push_back(ms);
    }

    pub fn begin<'a>(&'a self, label: &str) -> TimingGuard<'a> {
        let key = truncate_label(label);
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let row = ensure_row(&mut inner, &key, self.sample_limit, self.label_limit);
            row.pending = row.pending.saturating_add(1);
            row.peak = row.peak.max(row.pending);
        }
        TimingGuard {
            metrics: self,
            label: key,
            start: Instant::now(),
            finished: false,
        }
    }

    pub fn snapshot(&self) -> PerformanceSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows = Vec::with_capacity(inner.rows.len());
        for (label, row) in &inner.rows {
            let mut sorted: Vec<f64> = row.values.iter().copied().collect();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let percentile = |p: f64| -> Option<f64> {
                if sorted.is_empty() {
                    return None;
                }
                let rank = ((sorted.len() as f64) * p).ceil() as usize;
                sorted.get(rank.saturating_sub(1)).copied()
            };
            rows.push(TimingRow {
                label: label.clone(),
                count: row.count,
                pending: row.pending,
                peak_pending: row.peak,
                failures: row.failures,
                bytes: row.byte_measured.then_some(row.bytes),
                samples: sorted.len(),
                last_at: row.last_at,
                p50_ms: percentile(0.5),
                p95_ms: percentile(0.95),
                max_ms: sorted.last().copied(),
            });
        }
        PerformanceSnapshot {
            generated_at: now_ms(),
            started_at: self.started_at,
            sample_limit: self.sample_limit,
            rows,
        }
    }
}

/// Active timer span that records on `finish()` (or on `Drop` as failed if abandoned).
pub struct TimingGuard<'a> {
    metrics: &'a TimingMetrics,
    label: String,
    start: Instant,
    finished: bool,
}

impl TimingGuard<'_> {
    pub fn finish(mut self, failed: bool, bytes: Option<u64>) {
        self.record_done(failed, bytes);
    }

    fn record_done(&mut self, failed: bool, bytes: Option<u64>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let elapsed_ms = self.start.elapsed().as_secs_f64() * 1_000.0;
        let mut inner = self.metrics.inner.lock().unwrap_or_else(|e| e.into_inner());
        let row = ensure_row(
            &mut inner,
            &self.label,
            self.metrics.sample_limit,
            self.metrics.label_limit,
        );
        row.pending = row.pending.saturating_sub(1);
        row.count = row.count.saturating_add(1);
        if failed {
            row.failures = row.failures.saturating_add(1);
        }
        row.last_at = Some(now_ms());
        if let Some(b) = bytes {
            row.bytes = row.bytes.saturating_add(b);
            row.byte_measured = true;
        }
        if row.values.len() >= self.metrics.sample_limit {
            row.values.pop_front();
        }
        row.values.push_back(elapsed_ms);
    }
}

impl Drop for TimingGuard<'_> {
    fn drop(&mut self) {
        self.record_done(true, None);
    }
}

fn ensure_row<'a>(
    inner: &'a mut Inner,
    key: &str,
    sample_limit: usize,
    label_limit: usize,
) -> &'a mut RowState {
    if !inner.rows.contains_key(key) {
        while inner.rows.len() >= label_limit {
            if let Some(oldest) = inner.order.pop_front() {
                inner.rows.remove(&oldest);
            } else {
                break;
            }
        }
        inner.order.push_back(key.to_string());
        inner
            .rows
            .insert(key.to_string(), RowState::new(sample_limit));
    }
    inner.rows.get_mut(key).expect("row inserted")
}

fn truncate_label(label: &str) -> String {
    label.chars().take(MAX_LABEL_CHARS).collect()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_bounded_samples_and_percentiles() {
        let metrics = TimingMetrics::new(4, 2);
        metrics.record("RPC total task.list", 10.0, Some(100), false);
        metrics.record("RPC total task.list", 20.0, Some(200), false);
        metrics.record("RPC total task.list", 30.0, None, true);
        metrics.record("RPC total task.list", 40.0, None, false);
        metrics.record("RPC total task.list", 50.0, None, false);

        // Ignored invalid value.
        metrics.record("RPC total task.list", -1.0, None, false);
        metrics.record("RPC total task.list", f64::NAN, None, false);

        let snap = metrics.snapshot();
        assert_eq!(snap.rows.len(), 1);
        let row = &snap.rows[0];
        assert_eq!(row.count, 5);
        assert_eq!(row.failures, 1);
        assert_eq!(row.bytes, Some(300));
        assert_eq!(row.samples, 4);
        assert_eq!(row.p50_ms, Some(30.0));
        assert_eq!(row.p95_ms, Some(50.0));
        assert_eq!(row.max_ms, Some(50.0));

        // Evicts oldest label when label_limit is reached.
        metrics.record("b", 1.0, None, false);
        metrics.record("c", 2.0, None, false);
        let snap2 = metrics.snapshot();
        let labels: Vec<&str> = snap2.rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["b", "c"]);
    }

    #[test]
    fn guard_tracks_pending_and_peak() {
        let metrics = TimingMetrics::default();
        let g1 = metrics.begin("RPC total health");
        let g2 = metrics.begin("RPC total health");
        let mid = metrics.snapshot();
        assert_eq!(mid.rows[0].pending, 2);
        assert_eq!(mid.rows[0].peak_pending, 2);
        g1.finish(false, Some(42));
        g2.finish(true, Some(10));
        let end = metrics.snapshot();
        assert_eq!(end.rows[0].pending, 0);
        assert_eq!(end.rows[0].peak_pending, 2);
        assert_eq!(end.rows[0].count, 2);
        assert_eq!(end.rows[0].failures, 1);
        assert_eq!(end.rows[0].bytes, Some(52));
    }
}
