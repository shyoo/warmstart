//! Atomic persistence and monitor validation for window size/position (`window-state.json`).
//!
//! Mirrors `src/main/windowstate.ts`:
//! - Never throws on startup: missing, unreadable, or corrupt files fall back cleanly.
//! - Rejects bounds that are off-screen (e.g. a disconnected monitor) or below minimum window dimensions.
//! - Tracks the last unmaximized rectangle separately from `maximized: true` so unmaximizing or
//!   restarting after a maximized session restores both states faithfully.
//! - Writes via same-directory temp file + `sync_all` + `rename` so crashes never leave a
//!   truncated `window-state.json`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

/// Minimum dimensions matching `src-tauri/tauri.conf.json`.
pub const MIN_WINDOW_WIDTH: u32 = 960;
pub const MIN_WINDOW_HEIGHT: u32 = 600;

/// Maximum synchronous restore passes when settling cross-DPI transitions.
pub const MAX_RESTORE_PASSES: usize = 3;

/// Difference between a window's outer rect and client (inner) rect in physical pixels.
/// On Windows 11 with `decorations: false` and shadow borders, these vary by monitor DPI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFrameOffsets {
    pub width: i32,
    pub height: i32,
}

/// Outer window rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OuterRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Live geometry snapshot read from the OS window during startup restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub outer_x: i32,
    pub outer_y: i32,
    pub inner_width: u32,
    pub inner_height: u32,
    pub offsets: WindowFrameOffsets,
}

/// Platform hooks used by [`restore_window_bounds`] so cross-DPI restore logic is testable
/// without spawning native windows.
pub trait WindowGeometryOps {
    fn snapshot(&self) -> Option<WindowSnapshot>;
    fn set_outer_rect(&mut self, rect: OuterRect);
    fn maximize(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowBounds {
    pub fn as_rect(&self) -> MonitorRect {
        MonitorRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

pub fn window_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("window-state.json")
}

pub fn rectangles_overlap(a: MonitorRect, b: MonitorRect) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    let ax2 = i64::from(a.x) + i64::from(a.width);
    let ay2 = i64::from(a.y) + i64::from(a.height);
    let bx2 = i64::from(b.x) + i64::from(b.width);
    let by2 = i64::from(b.y) + i64::from(b.height);
    i64::from(a.x) < bx2
        && ax2 > i64::from(b.x)
        && i64::from(a.y) < by2
        && ay2 > i64::from(b.y)
}

pub fn is_valid_window_size(width: u32, height: u32) -> bool {
    width >= MIN_WINDOW_WIDTH && height >= MIN_WINDOW_HEIGHT
}

/// Compute the outer window rectangle whose client area equals `bounds.width × bounds.height`
/// given the window's current frame offsets.
pub fn outer_rect_for_inner_bounds(bounds: WindowBounds, offsets: WindowFrameOffsets) -> OuterRect {
    let width = (i64::from(bounds.width) + i64::from(offsets.width.max(0)))
        .clamp(1, i64::from(i32::MAX)) as i32;
    let height = (i64::from(bounds.height) + i64::from(offsets.height.max(0)))
        .clamp(1, i64::from(i32::MAX)) as i32;
    OuterRect {
        x: bounds.x,
        y: bounds.y,
        width,
        height,
    }
}

pub fn snapshot_matches_bounds(snapshot: WindowSnapshot, saved: WindowBounds) -> bool {
    snapshot.outer_x == saved.x
        && snapshot.outer_y == saved.y
        && snapshot.inner_width == saved.width
        && snapshot.inner_height == saved.height
}

/// Restore persisted window bounds synchronously across monitor DPI boundaries.
///
/// On Windows, moving a window onto a monitor with a different scale factor (e.g. 150% → 100%,
/// 110% → 100%, or 100% → 110%) fires `WM_DPICHANGED`, which lets `tao` rescale the window by
/// `new_dpi / old_dpi` and changes hidden frame offsets on undecorated shadow windows. Applying
/// the outer rect in bounded passes lets the DPI change and frame offsets settle before the
/// final exact rect is written, and before `maximize()` captures `rcNormalPosition`.
///
/// Returns the number of `set_outer_rect` calls issued.
pub fn restore_window_bounds<O: WindowGeometryOps>(saved: WindowBounds, ops: &mut O) -> usize {
    let mut passes = 0;
    while passes < MAX_RESTORE_PASSES {
        let Some(snap) = ops.snapshot() else {
            break;
        };
        if snapshot_matches_bounds(snap, saved) {
            break;
        }
        ops.set_outer_rect(outer_rect_for_inner_bounds(saved, snap.offsets));
        passes += 1;
    }
    if saved.maximized {
        ops.maximize();
    }
    passes
}

pub fn is_bounds_visible(bounds: WindowBounds, monitors: &[MonitorRect]) -> bool {
    if !is_valid_window_size(bounds.width, bounds.height) {
        return false;
    }
    let rect = bounds.as_rect();
    monitors.iter().any(|&m| rectangles_overlap(rect, m))
}

/// Update tracked bounds on resize/move without discarding normal geometry while maximized.
pub fn merge_window_bounds(
    previous: Option<WindowBounds>,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    minimized: bool,
    maximized: bool,
) -> Option<WindowBounds> {
    if minimized {
        return previous;
    }
    if maximized {
        return previous.map(|prev| WindowBounds {
            maximized: true,
            ..prev
        });
    }
    if !is_valid_window_size(width, height) {
        return previous;
    }
    Some(WindowBounds {
        x,
        y,
        width,
        height,
        maximized: false,
    })
}

/// Parse persisted JSON field-by-field; returns `None` when dimensions or coordinates are missing/invalid.
pub fn parse_window_bounds(raw: &str) -> Option<WindowBounds> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let obj = value.as_object()?;
    let x = obj.get("x")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
    let y = obj.get("y")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
    let width = obj
        .get("width")?
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())?;
    let height = obj
        .get("height")?
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())?;
    if !is_valid_window_size(width, height) {
        return None;
    }
    let maximized = obj
        .get("maximized")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(WindowBounds {
        x,
        y,
        width,
        height,
        maximized,
    })
}

/// Read `<data_dir>/window-state.json`, validating size and (when non-empty) monitor overlap.
pub fn read_window_bounds(data_dir: &Path, monitors: &[MonitorRect]) -> Option<WindowBounds> {
    let raw = std::fs::read_to_string(window_state_path(data_dir)).ok()?;
    let bounds = parse_window_bounds(&raw)?;
    if !monitors.is_empty() && !is_bounds_visible(bounds, monitors) {
        return None;
    }
    Some(bounds)
}

/// Atomically persist `bounds` to `<data_dir>/window-state.json`.
pub fn write_window_bounds_atomic(data_dir: &Path, bounds: &WindowBounds) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("failed to create data dir for window-state.json: {e}"))?;

    let mut encoded = serde_json::to_string_pretty(bounds)
        .map_err(|e| format!("failed to serialize window-state.json: {e}"))?;
    encoded.push('\n');

    let final_path = window_state_path(data_dir);
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = data_dir.join(format!(
        "window-state.json.tmp.{}.{}",
        std::process::id(),
        seq
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp window-state.json: {err}"));
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to rename window-state.json into place: {err}"));
    }

    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("warmstart-winstate-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn primary_monitor() -> MonitorRect {
        MonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        }
    }

    #[test]
    fn round_trip_persists_and_restores_valid_bounds() {
        let dir = temp_dir("roundtrip");
        let bounds = WindowBounds {
            x: 120,
            y: 80,
            width: 1680,
            height: 1050,
            maximized: true,
        };
        write_window_bounds_atomic(&dir, &bounds).unwrap();
        let restored = read_window_bounds(&dir, &[primary_monitor()]).unwrap();
        assert_eq!(restored, bounds);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_corrupt_or_undersized_files_without_panicking() {
        let dir = temp_dir("corrupt");
        let path = window_state_path(&dir);

        std::fs::write(&path, "{not-json").unwrap();
        assert_eq!(read_window_bounds(&dir, &[primary_monitor()]), None);

        std::fs::write(&path, r#"{"x":10,"y":10,"width":200,"height":150}"#).unwrap();
        assert_eq!(read_window_bounds(&dir, &[primary_monitor()]), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_offscreen_bounds_when_monitor_was_disconnected() {
        let dir = temp_dir("offscreen");
        let bounds = WindowBounds {
            x: -3000,
            y: 200,
            width: 1200,
            height: 800,
            maximized: false,
        };
        write_window_bounds_atomic(&dir, &bounds).unwrap();
        assert_eq!(read_window_bounds(&dir, &[primary_monitor()]), None);

        let left_monitor = MonitorRect {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
        };
        assert_eq!(
            read_window_bounds(&dir, &[primary_monitor(), left_monitor]),
            Some(bounds)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_bounds_keeps_normal_geometry_across_maximize_and_minimize() {
        let initial = WindowBounds {
            x: 100,
            y: 50,
            width: 1280,
            height: 820,
            maximized: false,
        };
        // Minimizing leaves the last bounds untouched.
        let while_min = merge_window_bounds(Some(initial), -32000, -32000, 960, 600, true, false);
        assert_eq!(while_min, Some(initial));

        // Maximizing sets maximized=true while keeping the unmaximized rectangle.
        let while_max = merge_window_bounds(while_min, 0, 0, 2560, 1440, false, true);
        assert_eq!(
            while_max,
            Some(WindowBounds {
                x: 100,
                y: 50,
                width: 1280,
                height: 820,
                maximized: true,
            })
        );

        // Unmaximizing & resizing updates the rectangle and clears maximized.
        let restored = merge_window_bounds(while_max, 200, 90, 1500, 920, false, false);
        assert_eq!(
            restored,
            Some(WindowBounds {
                x: 200,
                y: 90,
                width: 1500,
                height: 920,
                maximized: false,
            })
        );
    }

    #[derive(Clone, Debug)]
    struct MockMonitor {
        rect: MonitorRect,
        scale: f64,
        offsets: WindowFrameOffsets,
    }

    /// Simulates Win32 + `tao` behavior during startup restore:
    /// - Window is created on the primary monitor with its DPI and frame offsets.
    /// - Moving the window onto a monitor with a different DPI triggers `WM_DPICHANGED`,
    ///   rescaling the outer rect by `new_scale / old_scale` and updating frame offsets.
    /// - `WM_GETMINMAXINFO` clamps the requested inner size to `MIN_WINDOW * current_scale`
    ///   *before* `WM_DPICHANGED` updates `current_scale`.
    /// - `maximize()` records the current outer rect as `normal_rect`.
    struct FakeDpiWindow {
        monitors: Vec<MockMonitor>,
        scale: f64,
        offsets: WindowFrameOffsets,
        outer_x: i32,
        outer_y: i32,
        outer_w: i32,
        outer_h: i32,
        maximized: bool,
        normal_rect: Option<OuterRect>,
        calls: Vec<OuterRect>,
        maximize_saw_rect: Option<OuterRect>,
        ignore_next_dpi_triggers: usize,
        always_corrupt: bool,
    }

    impl FakeDpiWindow {
        fn new(monitors: Vec<MockMonitor>, x: i32, y: i32, inner_w: i32, inner_h: i32) -> Self {
            let primary = &monitors[0];
            Self {
                scale: primary.scale,
                offsets: primary.offsets,
                outer_x: x,
                outer_y: y,
                outer_w: inner_w + primary.offsets.width,
                outer_h: inner_h + primary.offsets.height,
                monitors,
                maximized: false,
                normal_rect: None,
                calls: Vec::new(),
                maximize_saw_rect: None,
                ignore_next_dpi_triggers: 0,
                always_corrupt: false,
            }
        }

        fn monitor_for_rect(&self, x: i32, y: i32, w: i32, h: i32) -> &MockMonitor {
            let x2 = i64::from(x) + i64::from(w);
            let y2 = i64::from(y) + i64::from(h);
            self.monitors
                .iter()
                .max_by_key(|m| {
                    let mx2 = i64::from(m.rect.x) + i64::from(m.rect.width);
                    let my2 = i64::from(m.rect.y) + i64::from(m.rect.height);
                    let ox = (x2.min(mx2) - i64::from(x).max(i64::from(m.rect.x))).max(0);
                    let oy = (y2.min(my2) - i64::from(y).max(i64::from(m.rect.y))).max(0);
                    ox * oy
                })
                .unwrap_or(&self.monitors[0])
        }

        fn current_rect(&self) -> OuterRect {
            OuterRect {
                x: self.outer_x,
                y: self.outer_y,
                width: self.outer_w,
                height: self.outer_h,
            }
        }
    }

    impl WindowGeometryOps for FakeDpiWindow {
        fn snapshot(&self) -> Option<WindowSnapshot> {
            Some(WindowSnapshot {
                outer_x: self.outer_x,
                outer_y: self.outer_y,
                inner_width: (self.outer_w - self.offsets.width).max(0) as u32,
                inner_height: (self.outer_h - self.offsets.height).max(0) as u32,
                offsets: self.offsets,
            })
        }

        fn set_outer_rect(&mut self, rect: OuterRect) {
            self.calls.push(rect);
            if self.always_corrupt {
                self.outer_x = rect.x + 1;
                self.outer_y = rect.y;
                self.outer_w = rect.width;
                self.outer_h = rect.height;
                return;
            }

            // WM_GETMINMAXINFO enforces min inner size at the current scale factor.
            let min_outer_w =
                (f64::from(MIN_WINDOW_WIDTH) * self.scale).round() as i32 + self.offsets.width;
            let min_outer_h =
                (f64::from(MIN_WINDOW_HEIGHT) * self.scale).round() as i32 + self.offsets.height;
            let mut next_w = rect.width.max(min_outer_w);
            let mut next_h = rect.height.max(min_outer_h);

            self.outer_x = rect.x;
            self.outer_y = rect.y;

            let target = self.monitor_for_rect(rect.x, rect.y, next_w, next_h).clone();
            let dpi_changed = (target.scale - self.scale).abs() > f64::EPSILON;
            if dpi_changed && self.ignore_next_dpi_triggers == 0 {
                // Simulate Windows 11 WM_DPICHANGED suggested_rect rescaling by new_scale / old_scale.
                let ratio = target.scale / self.scale;
                next_w = (f64::from(next_w) * ratio).round() as i32;
                next_h = (f64::from(next_h) * ratio).round() as i32;
                self.scale = target.scale;
                self.offsets = target.offsets;
            } else if self.ignore_next_dpi_triggers > 0 {
                self.ignore_next_dpi_triggers -= 1;
            }

            self.outer_w = next_w;
            self.outer_h = next_h;
        }

        fn maximize(&mut self) {
            self.maximized = true;
            self.maximize_saw_rect = Some(self.current_rect());
            self.normal_rect = Some(self.current_rect());
        }
    }

    fn offsets_for_scale(scale: f64) -> WindowFrameOffsets {
        if scale >= 1.5 {
            WindowFrameOffsets {
                width: 22,
                height: 13,
            }
        } else if scale >= 1.25 {
            WindowFrameOffsets {
                width: 18,
                height: 10,
            }
        } else {
            // 100% (96 dpi) and 110% (106 dpi) on Windows 11.
            WindowFrameOffsets {
                width: 16,
                height: 9,
            }
        }
    }

    #[test]
    fn restores_exact_bounds_across_mixed_dpi_monitors() {
        let cases: &[(&str, f64, f64, WindowBounds)] = &[
            (
                "150% primary -> 100% secondary (reproduces t1731 shrink)",
                1.5,
                1.0,
                WindowBounds {
                    x: -1426,
                    y: 1257,
                    width: 1410,
                    height: 1215,
                    maximized: false,
                },
            ),
            (
                "150% primary -> 100% secondary wide",
                1.5,
                1.0,
                WindowBounds {
                    x: -1430,
                    y: 100,
                    width: 1420,
                    height: 1800,
                    maximized: false,
                },
            ),
            (
                "110% primary -> 100% secondary",
                1.1,
                1.0,
                WindowBounds {
                    x: -1420,
                    y: 200,
                    width: 1300,
                    height: 980,
                    maximized: false,
                },
            ),
            (
                "100% primary -> 110% secondary (prevents grow)",
                1.0,
                1.1,
                WindowBounds {
                    x: -1420,
                    y: 200,
                    width: 1300,
                    height: 980,
                    maximized: false,
                },
            ),
            (
                "150% primary -> 110% secondary",
                1.5,
                1.1,
                WindowBounds {
                    x: -1400,
                    y: 300,
                    width: 1280,
                    height: 900,
                    maximized: false,
                },
            ),
            (
                "100% primary -> 150% secondary",
                1.0,
                1.5,
                WindowBounds {
                    x: -1400,
                    y: 100,
                    width: 1450,
                    height: 1100,
                    maximized: false,
                },
            ),
            (
                "200% primary -> 125% secondary",
                2.0,
                1.25,
                WindowBounds {
                    x: -1420,
                    y: 150,
                    width: 1320,
                    height: 1000,
                    maximized: false,
                },
            ),
        ];

        for (label, primary_scale, secondary_scale, saved) in cases {
            let monitors = vec![
                MockMonitor {
                    rect: MonitorRect {
                        x: 0,
                        y: 0,
                        width: 3840,
                        height: 2160,
                    },
                    scale: *primary_scale,
                    offsets: offsets_for_scale(*primary_scale),
                },
                MockMonitor {
                    rect: MonitorRect {
                        x: -1440,
                        y: 0,
                        width: 1440,
                        height: 2560,
                    },
                    scale: *secondary_scale,
                    offsets: offsets_for_scale(*secondary_scale),
                },
            ];
            let mut win = FakeDpiWindow::new(monitors, 380, 380, 2160, 1350);
            let passes = restore_window_bounds(*saved, &mut win);
            let snap = win.snapshot().unwrap();
            assert!(
                snapshot_matches_bounds(snap, *saved),
                "{label}: expected {saved:?}, got {snap:?} after {passes} passes ({:?})",
                win.calls
            );
            assert!(
                (win.scale - *secondary_scale).abs() < f64::EPSILON,
                "{label}: expected scale {secondary_scale}, got {}",
                win.scale
            );
            assert_eq!(passes, 2, "{label}: should settle in exactly 2 passes");
            assert!(!win.maximized, "{label}");
        }
    }

    #[test]
    fn restores_same_dpi_in_single_pass_and_skips_when_already_matching() {
        for scale in [1.0, 1.1, 1.5] {
            let monitors = vec![MockMonitor {
                rect: MonitorRect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale,
                offsets: offsets_for_scale(scale),
            }];
            let saved = WindowBounds {
                x: 691,
                y: 137,
                width: 2601,
                height: 1866,
                maximized: false,
            };
            let mut win = FakeDpiWindow::new(monitors, 380, 380, 2160, 1350);
            assert_eq!(restore_window_bounds(saved, &mut win), 1);
            assert!(snapshot_matches_bounds(win.snapshot().unwrap(), saved));
            // Restoring again is a zero-write no-op.
            assert_eq!(restore_window_bounds(saved, &mut win), 0);
        }
    }

    #[test]
    fn maximizes_only_after_exact_bounds_are_settled() {
        let monitors = vec![
            MockMonitor {
                rect: MonitorRect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale: 1.5,
                offsets: offsets_for_scale(1.5),
            },
            MockMonitor {
                rect: MonitorRect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 2560,
                },
                scale: 1.0,
                offsets: offsets_for_scale(1.0),
            },
        ];

        // Maximized on secondary (100%) monitor.
        let saved_secondary = WindowBounds {
            x: -1426,
            y: 1257,
            width: 1410,
            height: 1215,
            maximized: true,
        };
        let mut win_secondary = FakeDpiWindow::new(monitors.clone(), 380, 380, 2160, 1350);
        restore_window_bounds(saved_secondary, &mut win_secondary);
        assert!(win_secondary.maximized);
        assert_eq!(
            win_secondary.maximize_saw_rect,
            Some(OuterRect {
                x: -1426,
                y: 1257,
                width: 1426,
                height: 1224,
            })
        );

        // Maximized on primary (150%) monitor preserves exact normal position (not default 380,380).
        let saved_primary = WindowBounds {
            x: 691,
            y: 137,
            width: 2601,
            height: 1866,
            maximized: true,
        };
        let mut win_primary = FakeDpiWindow::new(monitors, 380, 380, 2160, 1350);
        restore_window_bounds(saved_primary, &mut win_primary);
        assert!(win_primary.maximized);
        assert_eq!(
            win_primary.maximize_saw_rect,
            Some(OuterRect {
                x: 691,
                y: 137,
                width: 2623,
                height: 1879,
            })
        );
    }

    #[test]
    fn restore_handles_delayed_dpi_transition_and_bounds_retries() {
        let monitors = vec![
            MockMonitor {
                rect: MonitorRect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale: 1.5,
                offsets: offsets_for_scale(1.5),
            },
            MockMonitor {
                rect: MonitorRect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 2560,
                },
                scale: 1.0,
                offsets: offsets_for_scale(1.0),
            },
        ];
        let saved = WindowBounds {
            x: -1426,
            y: 1257,
            width: 1410,
            height: 1215,
            maximized: false,
        };
        // DPI change arrives on pass 2 instead of pass 1; pass 3 still settles it exactly.
        let mut delayed = FakeDpiWindow::new(monitors.clone(), 380, 380, 2160, 1350);
        delayed.ignore_next_dpi_triggers = 1;
        assert_eq!(restore_window_bounds(saved, &mut delayed), MAX_RESTORE_PASSES);
        assert!(snapshot_matches_bounds(delayed.snapshot().unwrap(), saved));

        // A misbehaving window manager cannot cause an infinite loop.
        let mut stuck = FakeDpiWindow::new(monitors, 380, 380, 2160, 1350);
        stuck.always_corrupt = true;
        assert_eq!(restore_window_bounds(saved, &mut stuck), MAX_RESTORE_PASSES);
    }

    #[test]
    fn outer_rect_computation_clamps_negative_offsets_and_prevents_overflow() {
        let bounds = WindowBounds {
            x: -100,
            y: 50,
            width: u32::MAX,
            height: 800,
            maximized: false,
        };
        let rect = outer_rect_for_inner_bounds(
            bounds,
            WindowFrameOffsets {
                width: 22,
                height: -5,
            },
        );
        assert_eq!(
            rect,
            OuterRect {
                x: -100,
                y: 50,
                width: i32::MAX,
                height: 800,
            }
        );
    }

    #[test]
    fn repeated_restarts_never_drift_bounds() {
        let monitors = vec![
            MockMonitor {
                rect: MonitorRect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale: 1.5,
                offsets: offsets_for_scale(1.5),
            },
            MockMonitor {
                rect: MonitorRect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 2560,
                },
                scale: 1.0,
                offsets: offsets_for_scale(1.0),
            },
        ];
        let mut persisted = WindowBounds {
            x: -1400,
            y: 200,
            width: 1400,
            height: 1200,
            maximized: false,
        };
        for restart in 0..5 {
            let mut win = FakeDpiWindow::new(monitors.clone(), 380, 380, 2160, 1350);
            restore_window_bounds(persisted, &mut win);
            let snap = win.snapshot().unwrap();
            let merged = merge_window_bounds(
                Some(persisted),
                snap.outer_x,
                snap.outer_y,
                snap.inner_width,
                snap.inner_height,
                false,
                false,
            )
            .unwrap();
            assert_eq!(merged, persisted, "drift detected on restart {restart}");
            persisted = merged;
        }
    }
}
