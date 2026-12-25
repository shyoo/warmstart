//! Atomic persistence for app-owned `ui-settings.json`.
//!
//! Mirrors `src/main/uisettings.ts`:
//! - Never throws on startup: missing, unreadable, or corrupt files fall back to defaults.
//! - Validates each field individually so one bad or future-schema field cannot clobber others.
//! - Writes via same-directory temp file + `sync_all` + `rename` so crashes never leave a
//!   truncated `ui-settings.json`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::{EnterBehavior, ThemePreference, UiSettings};

static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn ui_settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui-settings.json")
}

/// Read `ui-settings.json` field-by-field, falling back to `UiSettings::default()` on error.
pub fn read_ui_settings(data_dir: &Path) -> UiSettings {
    let path = ui_settings_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(path) else {
        return UiSettings::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return UiSettings::default();
    };
    let Some(obj) = value.as_object() else {
        return UiSettings::default();
    };

    let defaults = UiSettings::default();
    let tray = obj
        .get("tray")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.tray);
    let enter_behavior = match obj.get("enterBehavior").and_then(Value::as_str) {
        Some("send") => EnterBehavior::Send,
        Some("newline") => EnterBehavior::Newline,
        _ => defaults.enter_behavior,
    };
    let theme = match obj.get("theme").and_then(Value::as_str) {
        Some("system") => ThemePreference::System,
        Some("light") => ThemePreference::Light,
        Some("dark") => ThemePreference::Dark,
        _ => defaults.theme,
    };
    let notifications = obj
        .get("notifications")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.notifications);
    let prevent_sleep = obj
        .get("preventSleep")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.prevent_sleep);

    UiSettings {
        tray,
        enter_behavior,
        theme,
        notifications,
        prevent_sleep,
    }
}

/// Atomically persist `settings` to `<data_dir>/ui-settings.json` via temp file + `sync_all` + rename.
pub fn write_ui_settings_atomic(data_dir: &Path, settings: &UiSettings) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("failed to create data dir for ui-settings.json: {e}"))?;

    let mut encoded = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("failed to serialize ui-settings.json: {e}"))?;
    encoded.push('\n');

    let final_path = ui_settings_path(data_dir);
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = data_dir.join(format!("ui-settings.json.tmp.{}.{}", std::process::id(), seq));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp ui-settings.json: {err}"));
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to rename ui-settings.json into place: {err}"));
    }

    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("warmstart-tauri-uisettings-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn missing_or_corrupt_file_returns_defaults() {
        let dir = make_temp_dir("missing-corrupt");
        assert_eq!(read_ui_settings(&dir), UiSettings::default());

        std::fs::write(ui_settings_path(&dir), "{ not valid json").unwrap();
        assert_eq!(read_ui_settings(&dir), UiSettings::default());

        std::fs::write(ui_settings_path(&dir), r#"["array-not-object"]"#).unwrap();
        assert_eq!(read_ui_settings(&dir), UiSettings::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_each_field_independently() {
        let dir = make_temp_dir("partial");
        std::fs::write(
            ui_settings_path(&dir),
            r#"{
              "tray": "yes-not-bool",
              "enterBehavior": "newline",
              "theme": "ultraviolet",
              "notifications": false,
              "preventSleep": 123
            }"#,
        )
        .unwrap();

        let loaded = read_ui_settings(&dir);
        let defaults = UiSettings::default();
        assert_eq!(loaded.tray, defaults.tray);
        assert_eq!(loaded.enter_behavior, EnterBehavior::Newline);
        assert_eq!(loaded.theme, defaults.theme);
        assert!(!loaded.notifications);
        assert_eq!(loaded.prevent_sleep, defaults.prevent_sleep);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_roundtrips_and_leaves_no_temp_files() {
        let dir = make_temp_dir("atomic");
        let expected = UiSettings {
            tray: true,
            enter_behavior: EnterBehavior::Newline,
            theme: ThemePreference::Dark,
            notifications: false,
            prevent_sleep: false,
        };
        let path = write_ui_settings_atomic(&dir, &expected).unwrap();
        assert_eq!(path, ui_settings_path(&dir));
        assert_eq!(read_ui_settings(&dir), expected);

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["ui-settings.json".to_string()]);

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("\"enterBehavior\": \"newline\""));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
