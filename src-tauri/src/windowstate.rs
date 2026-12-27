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
}
