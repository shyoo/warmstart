//! Native copy-on-write (CoW) filesystem capability probe.
//!
//! Replaces the PowerShell `Add-Type` / `GetVolumeInformationW` probe in `src/daemon/cow.ts`:
//! - **Windows:** direct `kernel32.dll` `GetVolumePathNameW` + `GetVolumeInformationW` checking
//!   `ReFS` + `FILE_SUPPORTS_BLOCK_REFCOUNTING` (`0x0800_0000`). Zero subprocess spawning.
//! - **macOS:** direct `statfs` reading `f_fstypename` for `apfs`.
//! - **Linux:** reads `/proc/self/mountinfo` for filesystem type (`btrfs`, `xfs`, etc.); note that
//!   `xfs` only supports reflink when formatted with `reflink=1`, so we verify with a native
//!   `FICLONE` ioctl probe when writable.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fspath::canonical_path;

/// Exact prefix required by Warmstart when a volume cannot clone.
pub const CANT_CLONE_PREFIX: &str = "this volume cannot clone; slots are full copies";

/// Copy-on-write cloning mechanism detected on a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CowMechanism {
    None,
    RefsBlockClone,
    ApfsClonefile,
    Reflink,
}

/// Measured CoW capability matching `CowCapability` in `src/shared/tasks.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CowCapability {
    pub supported: bool,
    pub filesystem: String,
    pub mechanism: CowMechanism,
    pub reason: String,
    pub measured_at: i64,
    pub probed_path: String,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn unsupported(
    filesystem: &str,
    detail: &str,
    probed_path: &str,
    measured_at: i64,
) -> CowCapability {
    let reason = if detail.is_empty() {
        CANT_CLONE_PREFIX.to_string()
    } else {
        format!("{CANT_CLONE_PREFIX} ({detail})")
    };
    CowCapability {
        supported: false,
        filesystem: if filesystem.is_empty() {
            "unknown".to_string()
        } else {
            filesystem.to_string()
        },
        mechanism: CowMechanism::None,
        reason,
        measured_at,
        probed_path: probed_path.to_string(),
    }
}

fn nearest_existing_dir(target: &Path) -> PathBuf {
    let mut current = canonical_path(target);
    while !current.exists() {
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    if current.exists() && !current.is_dir() {
        if let Some(parent) = current.parent() {
            if parent != current {
                return parent.to_path_buf();
            }
        }
    }
    current
}

/// Classify a Win32 volume query result without performing any I/O.
pub fn classify_win32_volume(
    target_root: &str,
    target_fs: &str,
    target_flags: u32,
    source_root: Option<&str>,
    probed_path: &str,
    measured_at: i64,
) -> CowCapability {
    const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
    let fs = if target_fs.is_empty() {
        "unknown"
    } else {
        target_fs
    };

    if let Some(src_root) = source_root {
        if target_root.is_empty()
            || src_root.is_empty()
            || !target_root.eq_ignore_ascii_case(src_root)
        {
            return unsupported(
                fs,
                &format!(
                    "source and pool are on different volumes: {} vs {}",
                    if src_root.is_empty() {
                        "unknown"
                    } else {
                        src_root
                    },
                    if target_root.is_empty() {
                        "unknown"
                    } else {
                        target_root
                    }
                ),
                probed_path,
                measured_at,
            );
        }
    }

    if fs.eq_ignore_ascii_case("ReFS") && (target_flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0 {
        let label = if target_root.is_empty() {
            probed_path
        } else {
            target_root
        };
        return CowCapability {
            supported: true,
            filesystem: "ReFS".to_string(),
            mechanism: CowMechanism::RefsBlockClone,
            reason: format!("ReFS block cloning supported on {label}"),
            measured_at,
            probed_path: probed_path.to_string(),
        };
    }

    let label = if target_root.is_empty() {
        probed_path
    } else {
        target_root
    };
    unsupported(fs, &format!("{fs} on {label}"), probed_path, measured_at)
}

/// Probe copy-on-write cloning support for `target_dir` (and across from `source_dir` if given).
///
/// Never assumes support and never spawns PowerShell on Windows.
pub fn probe_cow_support(target_dir: impl AsRef<Path>, source_dir: Option<&Path>) -> CowCapability {
    let probed = nearest_existing_dir(target_dir.as_ref());
    let probed_source = source_dir.map(nearest_existing_dir);
    let probed_str = probed.to_string_lossy().into_owned();
    let measured_at = now_unix_ms();

    #[cfg(windows)]
    {
        probe_win32(&probed, probed_source.as_deref(), &probed_str, measured_at)
    }

    #[cfg(target_os = "macos")]
    {
        probe_macos(&probed, probed_source.as_deref(), &probed_str, measured_at)
    }

    #[cfg(target_os = "linux")]
    {
        probe_linux(&probed, probed_source.as_deref(), &probed_str, measured_at)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = probed_source;
        unsupported(
            "unknown",
            "unsupported platform for native CoW probe",
            &probed_str,
            measured_at,
        )
    }
}

#[cfg(windows)]
fn probe_win32(
    probed: &Path,
    probed_source: Option<&Path>,
    probed_str: &str,
    measured_at: i64,
) -> CowCapability {
    let (target_root, target_fs, target_flags) =
        match crate::win32::query_volume_info(probed.as_os_str()) {
            Ok(info) => info,
            Err(err) => {
                return unsupported(
                    "unknown",
                    &format!("volume probe failed (Win32 error {err})"),
                    probed_str,
                    measured_at,
                );
            }
        };

    let source_root = if let Some(src) = probed_source {
        match crate::win32::query_volume_info(src.as_os_str()) {
            Ok((root, _, _)) => Some(root),
            Err(err) => {
                return unsupported(
                    &target_fs,
                    &format!("source volume probe failed (Win32 error {err})"),
                    probed_str,
                    measured_at,
                );
            }
        }
    } else {
        None
    };

    classify_win32_volume(
        &target_root,
        &target_fs,
        target_flags,
        source_root.as_deref(),
        probed_str,
        measured_at,
    )
}

#[cfg(target_os = "macos")]
fn probe_macos(
    probed: &Path,
    probed_source: Option<&Path>,
    probed_str: &str,
    measured_at: i64,
) -> CowCapability {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    if let Some(src) = probed_source {
        if let (Ok(sm), Ok(dm)) = (std::fs::metadata(src), std::fs::metadata(probed)) {
            if sm.dev() != dm.dev() {
                return unsupported(
                    "unknown",
                    "source and pool are on different volumes",
                    probed_str,
                    measured_at,
                );
            }
        }
    }

    // `struct statfs` layout on macOS (64-bit inode mode): f_fstypename is at fixed offset 64
    // (16-byte NUL-terminated array) on both x86_64 and aarch64 Darwin.
    #[repr(C)]
    struct StatFsRaw {
        bsize: u32,
        iosize: i32,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        fsid: [i32; 2],
        owner: u32,
        ftype: u32,
        flags: u32,
        fssubtype: u32,
        fstypename: [u8; 16],
        mntonname: [u8; 1024],
        mntfromname: [u8; 1024],
        flags_ext: u32,
        reserved: [u32; 7],
    }

    extern "C" {
        #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
        fn statfs(path: *const std::ffi::c_char, buf: *mut StatFsRaw) -> std::ffi::c_int;
    }

    let Ok(cpath) = CString::new(probed.as_os_str().as_bytes()) else {
        return unsupported("unknown", "path contains NUL byte", probed_str, measured_at);
    };
    let mut raw: StatFsRaw = unsafe { std::mem::zeroed() };
    let rc = unsafe { statfs(cpath.as_ptr(), &mut raw) };
    if rc != 0 {
        return unsupported(
            "unknown",
            &format!("statfs failed: {}", std::io::Error::last_os_error()),
            probed_str,
            measured_at,
        );
    }

    let end = raw
        .fstypename
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw.fstypename.len());
    let fs_name = CStr::from_bytes_with_nul(&raw.fstypename[..=end.min(15)])
        .ok()
        .and_then(|s| s.to_str().ok())
        .unwrap_or("unknown");

    if fs_name.eq_ignore_ascii_case("apfs") {
        CowCapability {
            supported: true,
            filesystem: "APFS".to_string(),
            mechanism: CowMechanism::ApfsClonefile,
            reason: "APFS clonefile supported (statfs f_fstypename=apfs)".to_string(),
            measured_at,
            probed_path: probed_str.to_string(),
        }
    } else {
        unsupported(fs_name, fs_name, probed_str, measured_at)
    }
}

#[cfg(target_os = "linux")]
fn probe_linux(
    probed: &Path,
    probed_source: Option<&Path>,
    probed_str: &str,
    measured_at: i64,
) -> CowCapability {
    use std::os::unix::fs::MetadataExt;

    let filesystem = linux_filesystem_for_path(probed).unwrap_or_else(|| "unknown".to_string());

    if let Some(src) = probed_source {
        if let (Ok(sm), Ok(dm)) = (std::fs::metadata(src), std::fs::metadata(probed)) {
            if sm.dev() != dm.dev() {
                return unsupported(
                    &filesystem,
                    "source and pool are on different volumes",
                    probed_str,
                    measured_at,
                );
            }
        }
    }

    let lower = filesystem.to_ascii_lowercase();
    if lower == "btrfs" {
        return CowCapability {
            supported: true,
            filesystem,
            mechanism: CowMechanism::Reflink,
            reason: "btrfs supports FICLONE reflink copy-on-write".to_string(),
            measured_at,
            probed_path: probed_str.to_string(),
        };
    }

    if lower == "xfs" {
        // XFS supports reflink only when formatted with `reflink=1`. Probe natively via FICLONE.
        if probe_linux_ficlone(probed) {
            return CowCapability {
                supported: true,
                filesystem,
                mechanism: CowMechanism::Reflink,
                reason: "XFS reflink (FICLONE) verified natively".to_string(),
                measured_at,
                probed_path: probed_str.to_string(),
            };
        }
        return unsupported(
            &filesystem,
            "xfs requires reflink=1 format option for FICLONE",
            probed_str,
            measured_at,
        );
    }

    unsupported(&filesystem, &filesystem, probed_str, measured_at)
}

#[cfg(target_os = "linux")]
fn linux_filesystem_for_path(path: &Path) -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let target = path.to_string_lossy();
    let mut best_len = 0usize;
    let mut best_fs: Option<String> = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = left.split_whitespace().collect();
        let Some(mount_point_raw) = fields.get(4) else {
            continue;
        };
        let mount_point = mount_point_raw.replace("\\040", " ");
        let matches = target == mount_point
            || mount_point == "/"
            || target
                .strip_prefix(&mount_point)
                .is_some_and(|rest| rest.starts_with('/'));
        if matches && mount_point.len() >= best_len {
            if let Some(fs_type) = right.split_whitespace().next() {
                best_len = mount_point.len();
                best_fs = Some(fs_type.to_string());
            }
        }
    }
    best_fs
}

#[cfg(target_os = "linux")]
fn probe_linux_ficlone(dir: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    const FICLONE: std::ffi::c_ulong = 0x4004_9409;

    extern "C" {
        fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
    }

    let token = format!("{}-{}", std::process::id(), now_unix_ms());
    let src_path = dir.join(format!(".warmstart-cow-probe-{token}-src"));
    let dst_path = dir.join(format!(".warmstart-cow-probe-{token}-dst"));

    let ok = (|| -> Option<bool> {
        std::fs::write(&src_path, b"warmstart-cow-probe\n").ok()?;
        let src = std::fs::File::open(&src_path).ok()?;
        let dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst_path)
            .ok()?;
        let rc = unsafe { ioctl(dst.as_raw_fd(), FICLONE, src.as_raw_fd()) };
        Some(rc == 0)
    })()
    .unwrap_or(false);

    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&dst_path);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_win32_volumes_accurately() {
        let refs_ok = classify_win32_volume(r"D:\", "ReFS", 0x0800_0000, Some(r"d:\"), r"D:\ws", 10);
        assert!(refs_ok.supported);
        assert_eq!(refs_ok.filesystem, "ReFS");
        assert_eq!(refs_ok.mechanism, CowMechanism::RefsBlockClone);

        let refs_no_flag = classify_win32_volume(r"D:\", "ReFS", 0, None, r"D:\ws", 10);
        assert!(!refs_no_flag.supported);
        assert_eq!(refs_no_flag.mechanism, CowMechanism::None);
        assert!(refs_no_flag.reason.starts_with(CANT_CLONE_PREFIX));

        let ntfs = classify_win32_volume(r"C:\", "NTFS", 0x03FF_FFFF, None, r"C:\ws", 10);
        assert!(!ntfs.supported);
        assert_eq!(ntfs.filesystem, "NTFS");
        assert!(ntfs.reason.contains("NTFS"));

        let cross_vol =
            classify_win32_volume(r"D:\", "ReFS", 0x0800_0000, Some(r"C:\"), r"D:\ws", 10);
        assert!(!cross_vol.supported);
        assert!(cross_vol.reason.contains("different volumes"));
    }

    #[test]
    fn live_probe_on_current_workspace_drive() {
        let cwd = std::env::current_dir().expect("cwd");
        let cap = probe_cow_support(&cwd, Some(&cwd));
        assert_ne!(cap.filesystem, "unknown", "expected real filesystem name: {cap:?}");
        assert!(cap.measured_at > 0);
        if cap.supported {
            assert_ne!(cap.mechanism, CowMechanism::None);
        } else {
            assert_eq!(cap.mechanism, CowMechanism::None);
            assert!(cap.reason.starts_with(CANT_CLONE_PREFIX));
        }

        // Non-existent nested path should walk up to its nearest existing directory.
        let missing_child = cwd.join("__warmstart_nonexistent_probe_dir__").join("nested");
        let cap_missing = probe_cow_support(&missing_child, None);
        assert_eq!(cap_missing.filesystem, cap.filesystem);
        assert_eq!(cap_missing.supported, cap.supported);
    }
}
