//! Environment variable lookup, tier resolution, and data-directory / endpoint discovery.
//!
//! Mirrors `src/shared/env.ts` and `src/daemon/paths.ts` at baseline `v0.3.18`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;

use warmstart_protocol::DaemonEndpoint;

const ENV_PREFIX: &str = "WARMSTART_";
const LEGACY_ENV_PREFIXES: &[&str] = &["MULTI_AGENT_CONTROLLER_"];

const APP_DIR: &str = "warmstart";
/// Ordered newest-first; see `src/daemon/paths.ts`.
const LEGACY_APP_DIRS: &[&str] = &["multi_agent_controller", "agentyard"];

static ADOPTED: Once = Once::new();

/// Execution tier assigned by the daemon via `WARMSTART_TIER` (never self-promoted by a caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Worker,
    Controller,
}

impl Tier {
    /// Resolve the tier from process environment variables.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| env::var(k).ok())
    }

    /// Resolve the tier using a custom environment lookup function (for testing).
    ///
    /// Strict case-sensitive match against `"controller"`; anything else defaults to `Worker`.
    pub fn from_lookup<F: Fn(&str) -> Option<String>>(lookup: F) -> Self {
        match app_env_with("TIER", lookup).as_deref() {
            Some("controller") => Tier::Controller,
            _ => Tier::Worker,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Worker => "worker",
            Tier::Controller => "controller",
        }
    }
}

/// Read `WARMSTART_<name>`, falling back to `LEGACY_ENV_PREFIXES` (empty strings count as unset).
pub fn app_env(name: &str) -> Option<String> {
    app_env_with(name, |k| env::var(k).ok())
}

/// Testable variant of [`app_env`].
pub fn app_env_with<F: Fn(&str) -> Option<String>>(name: &str, lookup: F) -> Option<String> {
    let current_key = format!("{ENV_PREFIX}{name}");
    if let Some(val) = lookup(&current_key) {
        if !val.is_empty() {
            return Some(val);
        }
    }
    for prefix in LEGACY_ENV_PREFIXES {
        let legacy_key = format!("{prefix}{name}");
        if let Some(val) = lookup(&legacy_key) {
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Platform target for data directory resolution (allows unit tests to cover all three OS layouts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacOs,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Other
        }
    }
}

fn non_empty_lookup<F: Fn(&str) -> Option<String>>(key: &str, lookup: &F) -> Option<String> {
    lookup(key).filter(|v| !v.is_empty())
}

fn home_dir_with<F: Fn(&str) -> Option<String>>(lookup: &F) -> PathBuf {
    if let Some(profile) = non_empty_lookup("USERPROFILE", lookup) {
        return PathBuf::from(profile);
    }
    if let (Some(drive), Some(path)) = (
        non_empty_lookup("HOMEDRIVE", lookup),
        non_empty_lookup("HOMEPATH", lookup),
    ) {
        return PathBuf::from(format!("{drive}{path}"));
    }
    if let Some(home) = non_empty_lookup("HOME", lookup) {
        return PathBuf::from(home);
    }
    PathBuf::from(".")
}

/// Compute the platform-default data directory for the given directory name.
pub fn platform_data_dir_with<F: Fn(&str) -> Option<String>>(
    platform: Platform,
    name: &str,
    lookup: &F,
) -> PathBuf {
    match platform {
        Platform::Windows => {
            let base = non_empty_lookup("APPDATA", lookup)
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir_with(lookup).join("AppData").join("Roaming"));
            base.join(name)
        }
        Platform::MacOs => home_dir_with(lookup)
            .join("Library")
            .join("Application Support")
            .join(name),
        Platform::Other => {
            let base = non_empty_lookup("XDG_DATA_HOME", lookup)
                .map(PathBuf::from)
                .unwrap_or_else(|| home_dir_with(lookup).join(".local").join("share"));
            base.join(name)
        }
    }
}

/// Compute legacy data directory candidates, newest name first.
pub fn legacy_data_dirs_with<F: Fn(&str) -> Option<String>>(
    platform: Platform,
    lookup: &F,
) -> Vec<PathBuf> {
    LEGACY_APP_DIRS
        .iter()
        .map(|name| platform_data_dir_with(platform, name, lookup))
        .collect()
}

/// Adopt a pre-rename data directory into `target` (never overwriting existing target entries).
///
/// Mirrors `adoptLegacyDataDir` in `src/daemon/paths.ts`.
pub fn adopt_legacy_data_dir_in(target: &Path, legacy_candidates: &[PathBuf]) {
    // Already ours: nothing to do, and nothing may be moved over it.
    if target.join(format!("{APP_DIR}.db")).exists() {
        return;
    }

    // First name that exists wins, newest first.
    let Some(legacy) = legacy_candidates
        .iter()
        .find(|dir| dir.as_path() != target && dir.exists())
    else {
        return;
    };

    if fs::create_dir_all(target).is_err() {
        return;
    }

    let Ok(entries) = fs::read_dir(legacy) else {
        return;
    };

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let mut renamed = name_str.to_string();
        for old in LEGACY_APP_DIRS {
            let db_prefix = format!("{old}.db");
            if let Some(suffix) = name_str.strip_prefix(&db_prefix) {
                renamed = format!("{APP_DIR}.db{suffix}");
                break;
            }
        }
        let to = target.join(&renamed);
        // Never overwrite an entry the target already has.
        if to.exists() {
            continue;
        }
        let _ = fs::rename(entry.path(), to);
    }

    // Only succeeds if genuinely empty; non-fatal if something remained behind.
    let _ = fs::remove_dir(legacy);
}

/// Resolve the data directory without running the process-global `Once` guard (for testing).
///
/// Returns `(path, should_adopt)` where `should_adopt` is `false` if overridden by env var.
pub fn resolve_data_dir_with<F: Fn(&str) -> Option<String>>(
    platform: Platform,
    lookup: F,
) -> (PathBuf, bool) {
    if let Some(override_dir) = app_env_with("DATA_DIR", &lookup) {
        if !override_dir.trim().is_empty() {
            return (PathBuf::from(override_dir), false);
        }
    }
    (platform_data_dir_with(platform, APP_DIR, &lookup), true)
}

/// Resolve Warmstart's data directory, adopting a legacy directory at most once per process.
pub fn data_dir() -> PathBuf {
    let platform = Platform::current();
    let lookup = |k: &str| env::var(k).ok();
    let (dir, should_adopt) = resolve_data_dir_with(platform, lookup);
    if should_adopt {
        let legacy = legacy_data_dirs_with(platform, &lookup);
        let target = dir.clone();
        ADOPTED.call_once(|| {
            adopt_legacy_data_dir_in(&target, &legacy);
        });
    }
    dir
}

/// Path to `orchestratord.json` inside Warmstart's data directory.
pub fn endpoint_path() -> PathBuf {
    data_dir().join("orchestratord.json")
}

/// Read and parse `orchestratord.json` from the given path.
pub fn read_endpoint(path: &Path) -> Result<DaemonEndpoint, String> {
    let raw = fs::read_to_string(path).map_err(|err| {
        format!(
            "orchestratord is not running (no endpoint at {}): {err}",
            path.display()
        )
    })?;
    serde_json::from_str::<DaemonEndpoint>(&raw).map_err(|err| {
        format!(
            "orchestratord is not running (no endpoint at {}): {err}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn map_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "warmstart-mcp-config-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn app_env_prefers_current_and_falls_back_on_unset_or_empty() {
        assert_eq!(
            app_env_with(
                "DATA_DIR",
                map_lookup(&[
                    ("WARMSTART_DATA_DIR", "/new"),
                    ("MULTI_AGENT_CONTROLLER_DATA_DIR", "/old"),
                ])
            ),
            Some("/new".into())
        );
        assert_eq!(
            app_env_with(
                "DATA_DIR",
                map_lookup(&[
                    ("WARMSTART_DATA_DIR", ""),
                    ("MULTI_AGENT_CONTROLLER_DATA_DIR", "/old"),
                ])
            ),
            Some("/old".into())
        );
        assert_eq!(
            app_env_with("DATA_DIR", map_lookup(&[("WARMSTART_DATA_DIR", "")])),
            None
        );
        assert_eq!(app_env_with("DATA_DIR", map_lookup(&[])), None);
    }

    #[test]
    fn tier_resolution_is_strict_and_defaults_to_worker() {
        assert_eq!(Tier::from_lookup(map_lookup(&[])), Tier::Worker);
        assert_eq!(
            Tier::from_lookup(map_lookup(&[("WARMSTART_TIER", "")])),
            Tier::Worker
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[("WARMSTART_TIER", "worker")])),
            Tier::Worker
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[("WARMSTART_TIER", "CONTROLLER")])),
            Tier::Worker
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[("WARMSTART_TIER", "admin")])),
            Tier::Worker
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[("WARMSTART_TIER", "controller")])),
            Tier::Controller
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[(
                "MULTI_AGENT_CONTROLLER_TIER",
                "controller"
            )])),
            Tier::Controller
        );
        assert_eq!(
            Tier::from_lookup(map_lookup(&[
                ("WARMSTART_TIER", "worker"),
                ("MULTI_AGENT_CONTROLLER_TIER", "controller"),
            ])),
            Tier::Worker
        );
    }

    #[test]
    fn platform_data_dirs_match_paths_ts() {
        let win_lookup = map_lookup(&[
            ("APPDATA", r"C:\Users\me\AppData\Roaming"),
            ("USERPROFILE", r"C:\Users\me"),
        ]);
        assert_eq!(
            platform_data_dir_with(Platform::Windows, "warmstart", &win_lookup),
            PathBuf::from(r"C:\Users\me\AppData\Roaming").join("warmstart")
        );

        let unix_lookup = map_lookup(&[
            ("XDG_DATA_HOME", "/home/me/.xdg"),
            ("HOME", "/home/me"),
        ]);
        assert_eq!(
            platform_data_dir_with(Platform::MacOs, "warmstart", &unix_lookup),
            PathBuf::from("/home/me")
                .join("Library")
                .join("Application Support")
                .join("warmstart")
        );
        assert_eq!(
            platform_data_dir_with(Platform::Other, "warmstart", &unix_lookup),
            PathBuf::from("/home/me/.xdg").join("warmstart")
        );
    }

    #[test]
    fn resolve_data_dir_respects_override_and_whitespace() {
        let (p, adopt) =
            resolve_data_dir_with(Platform::Other, map_lookup(&[("WARMSTART_DATA_DIR", "/custom")]));
        assert_eq!(p, PathBuf::from("/custom"));
        assert!(!adopt);

        let (p, adopt) = resolve_data_dir_with(
            Platform::Other,
            map_lookup(&[("MULTI_AGENT_CONTROLLER_DATA_DIR", "/legacy-custom")]),
        );
        assert_eq!(p, PathBuf::from("/legacy-custom"));
        assert!(!adopt);

        let (p, adopt) = resolve_data_dir_with(
            Platform::Other,
            map_lookup(&[
                ("WARMSTART_DATA_DIR", "   "),
                ("XDG_DATA_HOME", "/xdg"),
            ]),
        );
        assert_eq!(p, PathBuf::from("/xdg").join("warmstart"));
        assert!(adopt);
    }

    #[test]
    fn adopt_legacy_prefers_newest_renames_db_and_never_overwrites() {
        let root = temp_dir("adopt");
        let target = root.join("warmstart");
        let newest = root.join("multi_agent_controller");
        let oldest = root.join("agentyard");

        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("orchestratord.json"), "keep-me").unwrap();
        fs::write(target.join("Preferences"), "chromium").unwrap();

        fs::create_dir_all(&newest).unwrap();
        fs::write(newest.join("orchestratord.json"), "do-not-overwrite").unwrap();
        fs::write(newest.join("multi_agent_controller.db"), "db-data").unwrap();
        fs::write(newest.join("multi_agent_controller.db-wal"), "wal-data").unwrap();
        fs::write(newest.join("multi_agent_controller.db-shm"), "shm-data").unwrap();
        fs::write(newest.join("marker"), "from-newest").unwrap();

        fs::create_dir_all(&oldest).unwrap();
        fs::write(oldest.join("marker"), "from-oldest").unwrap();

        adopt_legacy_data_dir_in(&target, &[newest.clone(), oldest.clone()]);

        assert_eq!(
            fs::read_to_string(target.join("orchestratord.json")).unwrap(),
            "keep-me"
        );
        assert_eq!(
            fs::read_to_string(newest.join("orchestratord.json")).unwrap(),
            "do-not-overwrite"
        );
        assert_eq!(
            fs::read_to_string(target.join("Preferences")).unwrap(),
            "chromium"
        );
        assert_eq!(
            fs::read_to_string(target.join("warmstart.db")).unwrap(),
            "db-data"
        );
        assert_eq!(
            fs::read_to_string(target.join("warmstart.db-wal")).unwrap(),
            "wal-data"
        );
        assert_eq!(
            fs::read_to_string(target.join("warmstart.db-shm")).unwrap(),
            "shm-data"
        );
        assert_eq!(
            fs::read_to_string(target.join("marker")).unwrap(),
            "from-newest"
        );
        // Oldest directory left untouched.
        assert_eq!(
            fs::read_to_string(oldest.join("marker")).unwrap(),
            "from-oldest"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn adopt_legacy_skips_when_warmstart_db_exists() {
        let root = temp_dir("adopt-skip");
        let target = root.join("warmstart");
        let legacy = root.join("agentyard");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("warmstart.db"), "current").unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("extra"), "old").unwrap();

        adopt_legacy_data_dir_in(&target, std::slice::from_ref(&legacy));
        assert!(!target.join("extra").exists());
        assert!(legacy.join("extra").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_endpoint_parses_valid_and_reports_missing() {
        let root = temp_dir("ep");
        let missing = root.join("missing.json");
        let err = read_endpoint(&missing).unwrap_err();
        assert!(err.starts_with("orchestratord is not running (no endpoint at "));

        let ep_path = root.join("orchestratord.json");
        fs::write(
            &ep_path,
            r#"{"pid":1,"port":54321,"token":"tok","version":"0.3.18","startedAt":123}"#,
        )
        .unwrap();
        let ep = read_endpoint(&ep_path).unwrap();
        assert_eq!(ep.port, 54321);
        assert_eq!(ep.token, "tok");

        let _ = fs::remove_dir_all(&root);
    }
}
