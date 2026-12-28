//! Structured session stream lines for the Session TUI live view and backfill.
//!
//! Mirrors `describeStream` / `initLine` from the former TypeScript daemon (`src/daemon/stream.ts`).
//! These records are derived from each adapter's decoded [`StreamEvent`]s and never parse ANSI
//! screen output.

use serde::{Deserialize, Serialize};
use warmstart_adapters::StreamEvent;

/// Maximum structured lines retained per live or recently-exited session in memory.
pub const STREAM_LOG_LINES: usize = 500;

/// Visual classification of one structured [`SessionStreamLine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamLineKind {
    Text,
    Thinking,
    Tool,
    RateLimit,
    Result,
    Note,
}

/// Emphasis tone of one structured [`SessionStreamLine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamLineTone {
    Normal,
    Dim,
    Warn,
    Error,
}

/// One wire-ready record emitted over `session.stream` and returned by `session.streamlog`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStreamLine {
    pub seq: u64,
    pub ts: i64,
    pub kind: StreamLineKind,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tone: Option<StreamLineTone>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
}

/// Structured line prior to assigning monotonic `seq` and wall-clock `ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLineDraft {
    pub kind: StreamLineKind,
    pub text: String,
    pub detail: Option<String>,
    pub tone: Option<StreamLineTone>,
    pub thinking_tokens: Option<u64>,
}

impl StreamLineDraft {
    pub fn into_line(self, seq: u64, ts: i64) -> SessionStreamLine {
        SessionStreamLine {
            seq,
            ts,
            kind: self.kind,
            text: self.text,
            detail: self.detail,
            tone: self.tone,
            thinking_tokens: self.thinking_tokens,
        }
    }
}

/// What the daemon requested when spawning a session (fallback for unreported `init` fields).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnAsked {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
}

/// Build a session's opening header line, preferring vendor-reported values over requested ones.
pub fn init_line(
    model: Option<&str>,
    permission_mode: Option<&str>,
    asked: Option<&SpawnAsked>,
) -> String {
    let mut requested = false;
    let mut pick = |reported: Option<&str>, wanted: Option<&str>, fallback: &str| -> String {
        if let Some(r) = reported.map(str::trim).filter(|s| !s.is_empty()) {
            return r.to_string();
        }
        if let Some(w) = wanted.map(str::trim).filter(|s| !s.is_empty()) {
            requested = true;
            return w.to_string();
        }
        fallback.to_string()
    };

    let model_fallback = if asked.is_some() {
        "CLI default model"
    } else {
        "model unknown"
    };
    let mode_fallback = if asked.is_some() {
        "CLI default mode"
    } else {
        "mode unknown"
    };

    let mut parts = vec![pick(
        model,
        asked.and_then(|a| a.model.as_deref()),
        model_fallback,
    )];

    if let Some(effort) = asked
        .and_then(|a| a.effort.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let label = format!("{effort} effort");
        parts.push(pick(None, Some(label.as_str()), ""));
    }

    parts.push(pick(
        permission_mode,
        asked.and_then(|a| a.permission_mode.as_deref()),
        mode_fallback,
    ));

    let joined = parts.join(" · ");
    if requested {
        format!("{joined} (as requested)")
    } else {
        joined
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Format Unix epoch milliseconds as an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn format_iso_utc_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let tod_ms = ms.rem_euclid(86_400_000) as u64;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    let millis = tod_ms % 1_000;
    let secs = (tod_ms / 1_000) % 60;
    let mins = (tod_ms / 60_000) % 60;
    let hours = tod_ms / 3_600_000;

    format!("{year:04}-{m:02}-{d:02}T{hours:02}:{mins:02}:{secs:02}.{millis:03}Z")
}

/// Convert one decoded [`StreamEvent`] into a structured line for the Session TUI, if displayable.
pub fn describe_stream(
    event: &StreamEvent,
    asked: Option<&SpawnAsked>,
) -> Option<StreamLineDraft> {
    match event {
        StreamEvent::AssistantText { text, streamed } => {
            if *streamed || text.trim().is_empty() {
                return None;
            }
            Some(StreamLineDraft {
                kind: StreamLineKind::Text,
                text: text.clone(),
                detail: None,
                tone: None,
                thinking_tokens: None,
            })
        }
        StreamEvent::AssistantDelta { .. } => None,
        StreamEvent::ToolUse {
            summary, detail, ..
        } => Some(StreamLineDraft {
            kind: StreamLineKind::Tool,
            text: summary.clone(),
            detail: non_empty_trimmed(detail.as_deref()),
            tone: Some(StreamLineTone::Dim),
            thinking_tokens: None,
        }),
        StreamEvent::Thinking { tokens, .. } => Some(StreamLineDraft {
            kind: StreamLineKind::Thinking,
            text: "Thinking".to_string(),
            detail: None,
            tone: Some(StreamLineTone::Dim),
            thinking_tokens: Some(*tokens),
        }),
        StreamEvent::Init {
            model,
            permission_mode,
            ..
        } => Some(StreamLineDraft {
            kind: StreamLineKind::Note,
            text: init_line(model.as_deref(), permission_mode.as_deref(), asked),
            detail: None,
            tone: Some(StreamLineTone::Dim),
            thinking_tokens: None,
        }),
        StreamEvent::RateLimit { info } => {
            let windows = info
                .windows
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|w| {
                    let pct = if w.percent.is_finite() {
                        w.percent.round() as i64
                    } else {
                        0
                    };
                    format!("{} {pct}%", w.label)
                })
                .collect::<Vec<_>>()
                .join(" · ");
            let mut detail_parts = Vec::new();
            if !windows.is_empty() {
                detail_parts.push(windows);
            }
            if !info.rate_limit_type.trim().is_empty() {
                detail_parts.push(info.rate_limit_type.trim().to_string());
            }
            if let Some(resets_at) = info.resets_at {
                detail_parts.push(format!("resets {}", format_iso_utc_ms(resets_at)));
            }
            let detail = if detail_parts.is_empty() {
                None
            } else {
                Some(detail_parts.join(" · "))
            };
            let tone = if info.status == "allowed" {
                StreamLineTone::Dim
            } else {
                StreamLineTone::Warn
            };
            Some(StreamLineDraft {
                kind: StreamLineKind::RateLimit,
                text: format!("Rate limit: {}", info.status),
                detail,
                tone: Some(tone),
                thinking_tokens: None,
            })
        }
        StreamEvent::Result {
            text,
            is_error,
            terminal_reason,
            ..
        } => Some(StreamLineDraft {
            kind: StreamLineKind::Result,
            text: if *is_error {
                "Turn failed".to_string()
            } else {
                "Turn finished".to_string()
            },
            detail: non_empty_trimmed(terminal_reason.as_deref())
                .or_else(|| non_empty_trimmed(text.as_deref())),
            tone: Some(if *is_error {
                StreamLineTone::Error
            } else {
                StreamLineTone::Dim
            }),
            thinking_tokens: None,
        }),
        StreamEvent::TurnStatus {
            category,
            needs_action,
            ..
        } => {
            if category != "blocked" {
                return None;
            }
            Some(StreamLineDraft {
                kind: StreamLineKind::Note,
                text: "Waiting on you".to_string(),
                detail: non_empty_trimmed(needs_action.as_deref()),
                tone: Some(StreamLineTone::Warn),
                thinking_tokens: None,
            })
        }
        StreamEvent::Compact { pre_tokens, .. } => Some(StreamLineDraft {
            kind: StreamLineKind::Note,
            text: "Compacted".to_string(),
            detail: pre_tokens
                .filter(|&n| n > 0)
                .map(|n| format!("{}k pre", (n + 500) / 1000)),
            tone: Some(StreamLineTone::Dim),
            thinking_tokens: None,
        }),
        StreamEvent::Usage { .. } | StreamEvent::BackgroundTasks { .. } | StreamEvent::Other { .. } => {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_adapters::stream::{BackgroundTask, RateLimitInfo, StreamUsage};
    use warmstart_protocol::QuotaWindow;

    #[test]
    fn format_iso_utc_ms_handles_epoch_leap_and_modern_dates() {
        assert_eq!(format_iso_utc_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_utc_ms(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(
            format_iso_utc_ms(1_798_496_363_456),
            "2026-12-28T22:19:23.456Z"
        );
    }

    #[test]
    fn init_line_marks_fallbacks_as_requested() {
        assert_eq!(
            init_line(Some("claude-opus-5-5"), Some("auto"), None),
            "claude-opus-5-5 · auto"
        );
        assert_eq!(init_line(None, None, None), "model unknown · mode unknown");

        let asked = SpawnAsked {
            model: Some("gpt-5.6-sol".to_string()),
            effort: Some("high".to_string()),
            permission_mode: None,
        };
        assert_eq!(
            init_line(None, None, Some(&asked)),
            "gpt-5.6-sol · high effort · CLI default mode (as requested)"
        );
        assert_eq!(
            init_line(
                Some("reported-model"),
                Some("bypassPermissions"),
                Some(&SpawnAsked {
                    model: Some("wanted".to_string()),
                    effort: None,
                    permission_mode: Some("auto".to_string()),
                })
            ),
            "reported-model · bypassPermissions"
        );
    }

    #[test]
    fn describe_stream_maps_every_stream_event_variant() {
        // AssistantText: unstreamed non-blank emits text; streamed/blank omitted.
        let txt = describe_stream(
            &StreamEvent::AssistantText {
                text: "Hello world".into(),
                streamed: false,
            },
            None,
        )
        .expect("assistant text");
        assert_eq!(txt.kind, StreamLineKind::Text);
        assert_eq!(txt.text, "Hello world");
        assert_eq!(txt.detail, None);
        assert_eq!(txt.tone, None);
        assert!(describe_stream(
            &StreamEvent::AssistantText {
                text: "dup".into(),
                streamed: true,
            },
            None,
        )
        .is_none());
        assert!(describe_stream(
            &StreamEvent::AssistantText {
                text: "   \n ".into(),
                streamed: false,
            },
            None,
        )
        .is_none());

        // AssistantDelta omitted.
        assert!(describe_stream(&StreamEvent::AssistantDelta { text: "tok".into() }, None).is_none());

        // ToolUse preserves summary and trimmed detail.
        let tool = describe_stream(
            &StreamEvent::ToolUse {
                name: "Bash".into(),
                summary: "[run: cargo test]".into(),
                detail: Some("  cargo test --workspace \n".into()),
            },
            None,
        )
        .expect("tool use");
        assert_eq!(tool.kind, StreamLineKind::Tool);
        assert_eq!(tool.text, "[run: cargo test]");
        assert_eq!(tool.detail.as_deref(), Some("cargo test --workspace"));
        assert_eq!(tool.tone, Some(StreamLineTone::Dim));

        // Thinking keeps token estimate.
        let thinking =
            describe_stream(&StreamEvent::Thinking { tokens: 1234, start: true }, None)
                .expect("thinking");
        assert_eq!(thinking.kind, StreamLineKind::Thinking);
        assert_eq!(thinking.text, "Thinking");
        assert_eq!(thinking.tone, Some(StreamLineTone::Dim));
        assert_eq!(thinking.thinking_tokens, Some(1234));

        // Init builds opening note line.
        let init = describe_stream(
            &StreamEvent::Init {
                session_id: Some("s1".into()),
                model: Some("opus".into()),
                permission_mode: Some("auto".into()),
            },
            None,
        )
        .expect("init");
        assert_eq!(init.kind, StreamLineKind::Note);
        assert_eq!(init.text, "opus · auto");
        assert_eq!(init.tone, Some(StreamLineTone::Dim));

        // RateLimit: allowed -> dim, warning -> warn.
        let rl_allowed = describe_stream(
            &StreamEvent::RateLimit {
                info: RateLimitInfo {
                    status: "allowed".into(),
                    resets_at: Some(0),
                    rate_limit_type: "five_hour".into(),
                    overage_status: None,
                    is_using_overage: None,
                    overage_resets_at: None,
                    windows: Some(vec![QuotaWindow {
                        id: "5h".into(),
                        label: "5h".into(),
                        percent: 42.6,
                        resets_at: Some(0),
                        group: None,
                        duration_ms: None,
                    }]),
                },
            },
            None,
        )
        .expect("rate limit allowed");
        assert_eq!(rl_allowed.kind, StreamLineKind::RateLimit);
        assert_eq!(rl_allowed.text, "Rate limit: allowed");
        assert_eq!(
            rl_allowed.detail.as_deref(),
            Some("5h 43% · five_hour · resets 1970-01-01T00:00:00.000Z")
        );
        assert_eq!(rl_allowed.tone, Some(StreamLineTone::Dim));

        let rl_warn = describe_stream(
            &StreamEvent::RateLimit {
                info: RateLimitInfo {
                    status: "allowed_warning".into(),
                    resets_at: None,
                    rate_limit_type: "".into(),
                    overage_status: None,
                    is_using_overage: None,
                    overage_resets_at: None,
                    windows: None,
                },
            },
            None,
        )
        .expect("rate limit warn");
        assert_eq!(rl_warn.tone, Some(StreamLineTone::Warn));
        assert_eq!(rl_warn.detail, None);

        // Result: clean vs error, terminal_reason preferred over text.
        let res_ok = describe_stream(
            &StreamEvent::Result {
                text: Some("all good".into()),
                cost_usd: None,
                is_error: false,
                terminal_reason: None,
            },
            None,
        )
        .expect("result ok");
        assert_eq!(res_ok.kind, StreamLineKind::Result);
        assert_eq!(res_ok.text, "Turn finished");
        assert_eq!(res_ok.detail.as_deref(), Some("all good"));
        assert_eq!(res_ok.tone, Some(StreamLineTone::Dim));

        let res_err = describe_stream(
            &StreamEvent::Result {
                text: Some("fallback text".into()),
                cost_usd: None,
                is_error: true,
                terminal_reason: Some("rate_limited".into()),
            },
            None,
        )
        .expect("result err");
        assert_eq!(res_err.text, "Turn failed");
        assert_eq!(res_err.detail.as_deref(), Some("rate_limited"));
        assert_eq!(res_err.tone, Some(StreamLineTone::Error));

        // TurnStatus: only blocked emits.
        let blocked = describe_stream(
            &StreamEvent::TurnStatus {
                category: "blocked".into(),
                detail: None,
                needs_action: Some("Choose an option".into()),
            },
            None,
        )
        .expect("blocked status");
        assert_eq!(blocked.kind, StreamLineKind::Note);
        assert_eq!(blocked.text, "Waiting on you");
        assert_eq!(blocked.detail.as_deref(), Some("Choose an option"));
        assert_eq!(blocked.tone, Some(StreamLineTone::Warn));
        assert!(describe_stream(
            &StreamEvent::TurnStatus {
                category: "running".into(),
                detail: None,
                needs_action: None,
            },
            None,
        )
        .is_none());

        // Compact rounds to nearest k.
        let compact = describe_stream(
            &StreamEvent::Compact {
                pre_tokens: Some(123_600),
                duration_ms: Some(1000),
                trigger: None,
            },
            None,
        )
        .expect("compact");
        assert_eq!(compact.kind, StreamLineKind::Note);
        assert_eq!(compact.text, "Compacted");
        assert_eq!(compact.detail.as_deref(), Some("124k pre"));
        assert_eq!(compact.tone, Some(StreamLineTone::Dim));
        assert_eq!(
            describe_stream(
                &StreamEvent::Compact {
                    pre_tokens: Some(0),
                    duration_ms: None,
                    trigger: None,
                },
                None,
            )
            .expect("compact zero")
            .detail,
            None
        );

        // Usage, BackgroundTasks, Other omitted.
        assert!(describe_stream(
            &StreamEvent::Usage {
                usage: StreamUsage::default(),
                r#final: true,
            },
            None,
        )
        .is_none());
        assert!(describe_stream(
            &StreamEvent::BackgroundTasks {
                tasks: vec![BackgroundTask {
                    id: "b1".into(),
                    description: None,
                }],
            },
            None,
        )
        .is_none());
        assert!(describe_stream(&StreamEvent::other("heartbeat"), None).is_none());
    }

    #[test]
    fn session_stream_line_serializes_with_camel_case_and_omits_none_fields() {
        let line = SessionStreamLine {
            seq: 7,
            ts: 1234,
            kind: StreamLineKind::Thinking,
            text: "Thinking".into(),
            detail: None,
            tone: Some(StreamLineTone::Dim),
            thinking_tokens: Some(42),
        };
        let val = serde_json::to_value(&line).expect("serialize");
        assert_eq!(val["seq"], 7);
        assert_eq!(val["ts"], 1234);
        assert_eq!(val["kind"], "thinking");
        assert_eq!(val["text"], "Thinking");
        assert_eq!(val["tone"], "dim");
        assert_eq!(val["thinkingTokens"], 42);
        assert!(val.get("detail").is_none());
    }
}
