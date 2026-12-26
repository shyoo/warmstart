//! Platform data directories, legacy migration, and atomic endpoint publication.
//!
//! Mirrors `src/daemon/paths.ts` and the endpoint helpers in `src/daemon/lock.ts`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use uuid::Uuid;
use warmstart_protocol::DaemonEndpoint;

use crate::DaemonError;

pub const APP_DIR: &str = "warmstart";
/// Ordered newest-first; adopting the newer directory avoids losing post-rename state.
pub const LEGACY_APP_DIRS: &[&str] = &["multi_agent_controller", "agentyard"];

/// Standard file and subdirectory layout under one Warmstart data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonPaths {
    pub root: PathBuf,
}

impl DaemonPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn db(&self) -> PathBuf {
        self.root.join(format!("{APP_DIR}.db"))
    }

    pub fn endpoint(&self) -> PathBuf {
        self.root.join("orchestratord.json")
    }

    pub fn lock(&self) -> PathBuf {
        self.root.join("orchestratord.lock")
    }

    pub fn workers(&self) -> PathBuf {
        self.root.join("workers")
    }

    pub fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn cost_models(&self) -> PathBuf {
        self.root.join("costmodels")
    }

    pub fn backups(&self) -> PathBuf {
        self.root.join("backups")
    }

    pub fn adapters(&self) -> PathBuf {
        self.root.join("adapters")
    }
}

/// Resolve the data directory for one platform name.
pub fn platform_data_dir(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join(name);
        }
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.join("AppData").join("Roaming").join(name)
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.join("Library").join("Application Support").join(name)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join(name);
        }
        let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.join(".local").join("share").join(name)
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Resolve the daemon data directory. Returns `(dir, is_override)`.
///
/// Precedence: explicit config path -> `WARMSTART_DATA_DIR` -> platform default.
pub fn resolve_data_dir(explicit: Option<&Path>) -> (PathBuf, bool) {
    if let Some(dir) = explicit {
        return (dir.to_path_buf(), true);
    }
    if let Some(env_dir) = std::env::var_os("WARMSTART_DATA_DIR") {
        let s = env_dir.to_string_lossy();
        if !s.trim().is_empty() {
            return (PathBuf::from(env_dir), true);
        }
    }
    (platform_data_dir(APP_DIR), false)
}

/// Pre-rename data directories on this platform, newest first.
pub fn legacy_data_dirs() -> Vec<PathBuf> {
    LEGACY_APP_DIRS.iter().map(|n| platform_data_dir(n)).collect()
}

/// Summary of a legacy data-directory adoption attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdoptReport {
    pub adopted_from: Option<PathBuf>,
    pub moved_entries: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub removed_legacy_dir: bool,
}

/// Adopt the newest existing pre-rename data directory into `target` by moving entries.
///
/// Key invariant from `src/daemon/paths.ts`: checks for `<target>/warmstart.db`, NOT
/// `target.exists()`, because on Windows Electron's `Warmstart/` userData directory collides
/// case-insensitively with `warmstart/` before any database exists.
pub fn adopt_legacy_data_dir(target: &Path, legacy_dirs: &[PathBuf]) -> AdoptReport {
    let mut report = AdoptReport::default();
    if target.join(format!("{APP_DIR}.db")).exists() {
        return report;
    }

    let Some(legacy) = legacy_dirs
        .iter()
        .find(|dir| !warmstart_os::same_path(dir, target) && dir.exists())
    else {
        return report;
    };

    if fs::create_dir_all(target).is_err() {
        return report;
    }
    report.adopted_from = Some(legacy.clone());

    let Ok(entries) = fs::read_dir(legacy) else {
        return report;
    };

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        let renamed = rename_legacy_db_entry(&name_str);
        let to = target.join(&renamed);
        if to.exists() {
            report.skipped_existing.push(renamed);
            continue;
        }
        if fs::rename(entry.path(), &to).is_ok() {
            report.moved_entries.push(renamed);
        }
    }

    // Only removes if genuinely empty; leftovers stay intact for inspection.
    if fs::remove_dir(legacy).is_ok() {
        report.removed_legacy_dir = true;
    }

    report
}

fn rename_legacy_db_entry(entry: &str) -> String {
    for old in LEGACY_APP_DIRS {
        let prefix = format!("{old}.db");
        if let Some(suffix) = entry.strip_prefix(&prefix) {
            return format!("{APP_DIR}.db{suffix}");
        }
    }
    entry.to_string()
}

/// Atomically write `<dataDir>/orchestratord.json` (mode `0600` on Unix).
pub fn publish_endpoint(path: &Path, endpoint: &DaemonEndpoint) -> Result<(), DaemonError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let payload = serde_json::to_vec_pretty(endpoint)?;
    let tmp_path = parent.join(format!(
        ".orchestratord.json.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Read an existing `orchestratord.json`, returning `None` if absent or malformed.
pub fn read_endpoint(path: &Path) -> Option<DaemonEndpoint> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Remove `orchestratord.json` only if it still names this daemon's `(pid, token)`.
pub fn clear_endpoint_if_owned(path: &Path, pid: u32, token: &str) -> bool {
    let Some(existing) = read_endpoint(path) else {
        return false;
    };
    if existing.pid != pid || existing.token != token {
        return false;
    }
    fs::remove_file(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "warmstart-daemon-paths-{tag}-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn adopts_newest_legacy_dir_even_when_target_dir_already_exists() {
        let tmp = TempDir::new("adopt");
        let target = tmp.0.join("warmstart");
        let newer = tmp.0.join("multi_agent_controller");
        let older = tmp.0.join("agentyard");

        // Target exists (simulating Chromium's Warmstart/ folder) with NO warmstart.db.
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("Preferences"), "{}").unwrap();
        fs::create_dir_all(newer.join("workers").join("w1")).unwrap();
        fs::write(newer.join("multi_agent_controller.db"), "db").unwrap();
        fs::write(newer.join("multi_agent_controller.db-wal"), "wal").unwrap();
        fs::write(newer.join("workers").join("w1").join("auth.json"), "{}").unwrap();
        fs::create_dir_all(&older).unwrap();
        fs::write(older.join("agentyard.db"), "old-db").unwrap();

        let report = adopt_legacy_data_dir(&target, &[newer.clone(), older.clone()]);
        assert_eq!(report.adopted_from.as_deref(), Some(newer.as_path()));
        assert!(target.join("warmstart.db").exists());
        assert!(target.join("warmstart.db-wal").exists());
        assert!(target.join("workers").join("w1").join("auth.json").exists());
        assert!(report.removed_legacy_dir);
        assert!(!newer.exists());
        // Older directory stays untouched.
        assert!(older.join("agentyard.db").exists());
    }

    #[test]
    fn skips_adoption_when_target_db_already_exists() {
        let tmp = TempDir::new("skip");
        let target = tmp.0.join("warmstart");
        let legacy = tmp.0.join("agentyard");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("warmstart.db"), "current").unwrap();
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("agentyard.db"), "legacy").unwrap();

        let report = adopt_legacy_data_dir(&target, std::slice::from_ref(&legacy));
        assert!(report.adopted_from.is_none());
        assert!(legacy.join("agentyard.db").exists());
        assert_eq!(fs::read_to_string(target.join("warmstart.db")).unwrap(), "current");
    }

    #[test]
    fn repoints_isolation_roots_after_adoption() {
        let tmp = TempDir::new("repoint");
        let legacy = tmp.0.join("multi_agent_controller");
        let target = tmp.0.join("warmstart");
        fs::create_dir_all(&legacy).unwrap();
        let db = warmstart_db::Db::open(legacy.join("multi_agent_controller.db")).unwrap();
        let worker_root = legacy.join("workers").join("claude-1");
        db.insert_worker(&warmstart_db::NewWorker {
            id: "w1".to_string(),
            adapter_id: "claude-code".to_string(),
            label: "Claude 1".to_string(),
            isolation_root: worker_root.to_string_lossy().into_owned(),
            created_at: 1,
        })
        .unwrap();
        drop(db);

        let report = adopt_legacy_data_dir(&target, std::slice::from_ref(&legacy));
        assert!(report.adopted_from.is_some());

        let db = warmstart_db::Db::open(target.join("warmstart.db")).unwrap();
        let changed = db.repoint_isolation_roots(&target, &[legacy]).unwrap();
        assert_eq!(changed, 1);
        let worker = db.get_worker("w1").unwrap().unwrap();
        assert!(warmstart_os::same_path(
            &worker.isolation_root,
            target.join("workers").join("claude-1")
        ));
    }

    #[test]
    fn endpoint_publish_read_and_owned_clear() {
        let tmp = TempDir::new("endpoint");
        let path = tmp.0.join("orchestratord.json");
        let ep = DaemonEndpoint {
            pid: 1234,
            port: 49999,
            token: "tok-a".to_string(),
            version: "0.3.18".to_string(),
            started_at: 1000,
        };
        publish_endpoint(&path, &ep).unwrap();
        assert_eq!(read_endpoint(&path), Some(ep.clone()));

        // Wrong pid or wrong token must NOT remove the file.
        assert!(!clear_endpoint_if_owned(&path, 9999, "tok-a"));
        assert!(!clear_endpoint_if_owned(&path, 1234, "tok-b"));
        assert!(path.exists());

        assert!(clear_endpoint_if_owned(&path, 1234, "tok-a"));
        assert!(!path.exists());
    }
}
