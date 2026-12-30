//! Canonical path formatting and comparison.
//!
//! Mirrors `src/daemon/fspath.ts`:
//! - On Windows, filesystems are case-insensitive while paths carry mixed casing (`c:\Dev` vs
//!   `C:\Dev`), forward/backslash variations, and extended-length prefixes (`\\?\`). `canonical_path`
//!   uppercases only the drive letter to preserve display casing, while `same_path` and
//!   `within_path` fold case for comparison only.
//! - On Unix, paths are case-sensitive and are never folded.

use std::path::{Path, PathBuf};

/// Return a single canonical spelling for `path` without touching the filesystem.
pub fn canonical_path(path: impl AsRef<Path>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    let raw = path.as_ref().to_string_lossy();
    let cwd_str = cwd.to_string_lossy();
    let normalized = if cfg!(windows) {
        canonical_windows_str(&raw, &cwd_str)
    } else {
        canonical_unix_str(&raw, &cwd_str)
    };
    PathBuf::from(normalized)
}

/// Lexically normalize `path` without touching the filesystem or altering prefix casing.
///
/// - Collapses `.` and `..` segments cleanly (clamping `..` at rooted prefixes while preserving
///   leading `..` on relative paths).
/// - Normalizes separators to `\` on Windows (`/` on POSIX).
/// - Preserves drive prefixes (`c:\`, `C:\`, `c:`), extended-length/device prefixes (`\\?\c:\`,
///   `\\?\UNC\server\share\`, `\\.\`), and UNC prefixes (`\\server\share\`) verbatim.
pub fn normalize_lexical_path(path: impl AsRef<Path>) -> PathBuf {
    let raw = path.as_ref().to_string_lossy();
    let normalized = if cfg!(windows) {
        normalize_windows_lexical(&raw)
    } else {
        normalize_posix_lexical(&raw)
    };
    PathBuf::from(normalized)
}

/// Do `a` and `b` name the same path?
pub fn same_path(a: impl AsRef<Path>, b: impl AsRef<Path>) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd_str = cwd.to_string_lossy();
    if cfg!(windows) {
        same_windows_str(
            &a.as_ref().to_string_lossy(),
            &b.as_ref().to_string_lossy(),
            &cwd_str,
        )
    } else {
        same_unix_str(
            &a.as_ref().to_string_lossy(),
            &b.as_ref().to_string_lossy(),
            &cwd_str,
        )
    }
}

/// Is `child` the same directory as `parent`, or somewhere beneath it?
///
/// Pure lexical arithmetic matching `src/daemon/fspath.ts` (`ws10` is NOT within `ws1`).
pub fn within_path(parent: impl AsRef<Path>, child: impl AsRef<Path>) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd_str = cwd.to_string_lossy();
    if cfg!(windows) {
        within_windows_str(
            &parent.as_ref().to_string_lossy(),
            &child.as_ref().to_string_lossy(),
            &cwd_str,
        )
    } else {
        within_unix_str(
            &parent.as_ref().to_string_lossy(),
            &child.as_ref().to_string_lossy(),
            &cwd_str,
        )
    }
}

fn strip_windows_extended_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 4
            && bytes[..3].eq_ignore_ascii_case(b"UNC")
            && bytes[3] == b'\\'
        {
            return format!(r"\\{}", &rest[4..]);
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    s.to_string()
}

fn split_windows_root(s: &str) -> (Option<String>, &str) {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        if bytes.len() >= 3 && bytes[2] == b'\\' {
            return (Some(format!("{drive}:\\")), &s[3..]);
        }
        return (Some(format!("{drive}:")), &s[2..]);
    }
    if let Some(unc) = s.strip_prefix(r"\\") {
        let trimmed = unc.trim_start_matches('\\');
        if let Some(sep1) = trimmed.find('\\') {
            let server = &trimmed[..sep1];
            let after_server = trimmed[sep1..].trim_start_matches('\\');
            if !server.is_empty() {
                if let Some(sep2) = after_server.find('\\') {
                    let share = &after_server[..sep2];
                    let rest = &after_server[sep2..];
                    if !share.is_empty() {
                        return (Some(format!(r"\\{server}\{share}\")), rest);
                    }
                } else if !after_server.is_empty() {
                    return (Some(format!(r"\\{server}\{after_server}\")), "");
                }
            }
        }
    }
    if let Some(rest) = s.strip_prefix('\\') {
        return (Some("\\".to_string()), rest);
    }
    (None, s)
}

fn collapse_segments(rest: &str, sep: char) -> Vec<&str> {
    let mut stack = Vec::new();
    for part in rest.split(sep) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            stack.pop();
            continue;
        }
        stack.push(part);
    }
    stack
}

fn collapse_lexical_segments(rest: &str, sep: char, is_rooted: bool) -> Vec<&str> {
    let mut stack: Vec<&str> = Vec::new();
    for part in rest.split(sep) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(last) = stack.last() {
                if *last != ".." {
                    stack.pop();
                    continue;
                }
            }
            if !is_rooted {
                stack.push("..");
            }
            continue;
        }
        stack.push(part);
    }
    stack
}

fn split_unc_server_share<'a>(after_prefix: &'a str) -> Option<(&'a str, &'a str, Option<&'a str>)> {
    let trimmed = after_prefix.trim_start_matches('\\');
    let sep1 = trimmed.find('\\')?;
    let server = &trimmed[..sep1];
    if server.is_empty() {
        return None;
    }
    let after_server = trimmed[sep1 + 1..].trim_start_matches('\\');
    if after_server.is_empty() {
        return None;
    }
    if let Some(sep2) = after_server.find('\\') {
        let share = &after_server[..sep2];
        if share.is_empty() {
            return None;
        }
        Some((server, share, Some(&after_server[sep2 + 1..])))
    } else {
        Some((server, after_server, None))
    }
}

fn split_windows_verbatim_prefix(s: &str) -> (String, bool, &str) {
    // Extended-length or device namespace prefix: `\\?\...` or `\\.\...`.
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        let ext = &s[..4];
        let after = &s[4..];
        let ab = after.as_bytes();
        // `\\?\UNC\server\share[\rest]`
        if ab.len() >= 4 && ab[..3].eq_ignore_ascii_case(b"UNC") && ab[3] == b'\\' {
            let unc_tag = &after[..4];
            if let Some((server, share, maybe_rest)) = split_unc_server_share(&after[4..]) {
                return match maybe_rest {
                    Some(rest) => (format!(r"{ext}{unc_tag}{server}\{share}\"), true, rest),
                    None => (format!(r"{ext}{unc_tag}{server}\{share}"), true, ""),
                };
            }
        }
        // `\\?\c:\rest` or `\\?\c:rest`
        if ab.len() >= 2 && ab[0].is_ascii_alphabetic() && ab[1] == b':' {
            let drive = &after[..2];
            if ab.len() >= 3 && ab[2] == b'\\' {
                return (format!(r"{ext}{drive}\"), true, &after[3..]);
            }
            return (format!("{ext}{drive}"), false, &after[2..]);
        }
        return (ext.to_string(), true, after);
    }

    // Drive prefix: `c:\rest` or `c:rest` (preserving original drive-letter case).
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &s[..2];
        if bytes.len() >= 3 && bytes[2] == b'\\' {
            return (format!(r"{drive}\"), true, &s[3..]);
        }
        return (drive.to_string(), false, &s[2..]);
    }

    // UNC prefix: `\\server\share[\rest]`.
    if let Some(after) = s.strip_prefix(r"\\") {
        if let Some((server, share, maybe_rest)) = split_unc_server_share(after) {
            return match maybe_rest {
                Some(rest) => (format!(r"\\{server}\{share}\"), true, rest),
                None => (format!(r"\\{server}\{share}"), true, ""),
            };
        }
        return (r"\\".to_string(), true, after);
    }

    // Root-relative: `\rest`.
    if let Some(rest) = s.strip_prefix('\\') {
        return ("\\".to_string(), true, rest);
    }

    (String::new(), false, s)
}

pub(crate) fn normalize_windows_lexical(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let slashes = raw.replace('/', "\\");
    let (prefix, is_rooted, rest) = split_windows_verbatim_prefix(&slashes);
    let segs = collapse_lexical_segments(rest, '\\', is_rooted);
    if segs.is_empty() {
        if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix
        }
    } else if prefix.is_empty() || prefix.ends_with('\\') || prefix.ends_with(':') {
        format!("{prefix}{}", segs.join("\\"))
    } else {
        format!(r"{prefix}\{}", segs.join("\\"))
    }
}

pub(crate) fn normalize_posix_lexical(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let (prefix, is_rooted, rest) = if let Some(after) = raw.strip_prefix('/') {
        ("/", true, after)
    } else {
        ("", false, raw)
    };
    let segs = collapse_lexical_segments(rest, '/', is_rooted);
    if segs.is_empty() {
        if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix.to_string()
        }
    } else {
        format!("{prefix}{}", segs.join("/"))
    }
}

pub(crate) fn canonical_windows_str(raw: &str, cwd: &str) -> String {
    let slashes = raw.replace('/', "\\");
    let stripped = strip_windows_extended_prefix(&slashes);
    let cwd_slashes = cwd.replace('/', "\\");
    let cwd_stripped = strip_windows_extended_prefix(&cwd_slashes);

    let (root, rest) = split_windows_root(&stripped);
    let resolved_full = match root {
        // Absolute drive root (e.g. `C:\foo`) or UNC root (e.g. `\\server\share\foo`).
        Some(r) if r.ends_with('\\') && r.len() >= 3 => {
            let segs = collapse_segments(rest, '\\');
            if segs.is_empty() {
                r
            } else {
                format!("{r}{}", segs.join("\\"))
            }
        }
        // Root-relative (e.g. `\foo`): borrow drive/UNC root from cwd.
        Some(r) if r == "\\" => {
            let (cwd_root, _) = split_windows_root(&cwd_stripped);
            let base = cwd_root
                .filter(|cr| cr.ends_with('\\') && cr.len() >= 3)
                .unwrap_or_else(|| "\\".to_string());
            let segs = collapse_segments(rest, '\\');
            if segs.is_empty() {
                base
            } else {
                format!("{base}{}", segs.join("\\"))
            }
        }
        // Drive-relative (e.g. `C:foo`): resolve against cwd if same drive, else `C:\foo`.
        Some(r) if r.len() == 2 && r.ends_with(':') => {
            let (cwd_root, cwd_rest) = split_windows_root(&cwd_stripped);
            let base_drive = format!("{r}\\");
            let combined = match cwd_root {
                Some(cr) if cr.to_ascii_uppercase().starts_with(&r) && cr.ends_with('\\') => {
                    format!("{cwd_rest}\\{rest}")
                }
                _ => rest.to_string(),
            };
            let segs = collapse_segments(&combined, '\\');
            if segs.is_empty() {
                base_drive
            } else {
                format!("{base_drive}{}", segs.join("\\"))
            }
        }
        // Pure relative path.
        _ => {
            let (cwd_root, cwd_rest) = split_windows_root(&cwd_stripped);
            let base = cwd_root.unwrap_or_default();
            let combined = if cwd_rest.is_empty() {
                rest.to_string()
            } else if rest.is_empty() {
                cwd_rest.to_string()
            } else {
                format!("{cwd_rest}\\{rest}")
            };
            let segs = collapse_segments(&combined, '\\');
            if base.is_empty() {
                segs.join("\\")
            } else if segs.is_empty() {
                base
            } else if base.ends_with('\\') {
                format!("{base}{}", segs.join("\\"))
            } else {
                format!("{base}\\{}", segs.join("\\"))
            }
        }
    };

    // Uppercase drive letter only (preserve display casing of the rest).
    let bytes = resolved_full.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        format!("{drive}{}", &resolved_full[1..])
    } else {
        resolved_full
    }
}

pub(crate) fn canonical_unix_str(raw: &str, cwd: &str) -> String {
    let combined = if raw.starts_with('/') || cwd.is_empty() {
        raw.to_string()
    } else {
        format!("{cwd}/{raw}")
    };
    let is_abs = combined.starts_with('/');
    let segs = collapse_segments(&combined, '/');
    if is_abs {
        if segs.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segs.join("/"))
        }
    } else {
        segs.join("/")
    }
}

pub(crate) fn same_windows_str(a: &str, b: &str, cwd: &str) -> bool {
    canonical_windows_str(a, cwd).to_lowercase() == canonical_windows_str(b, cwd).to_lowercase()
}

pub(crate) fn same_unix_str(a: &str, b: &str, cwd: &str) -> bool {
    canonical_unix_str(a, cwd) == canonical_unix_str(b, cwd)
}

pub(crate) fn within_windows_str(parent: &str, child: &str, cwd: &str) -> bool {
    let from = canonical_windows_str(parent, cwd).to_lowercase();
    let to = canonical_windows_str(child, cwd).to_lowercase();
    if from == to {
        return true;
    }
    let prefix = if from.ends_with('\\') {
        from
    } else {
        format!("{from}\\")
    };
    to.starts_with(&prefix)
}

pub(crate) fn within_unix_str(parent: &str, child: &str, cwd: &str) -> bool {
    let from = canonical_unix_str(parent, cwd);
    let to = canonical_unix_str(child, cwd);
    if from == to {
        return true;
    }
    let prefix = if from.ends_with('/') {
        from
    } else {
        format!("{from}/")
    };
    to.starts_with(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_drive_and_slash_normalization() {
        assert_eq!(
            canonical_windows_str("c:/Dev/warmstart/./src/../src/", r"D:\other"),
            r"C:\Dev\warmstart\src"
        );
        assert_eq!(
            canonical_windows_str(r"\\?\c:\Dev\warmstart\", r"D:\other"),
            r"C:\Dev\warmstart"
        );
        assert_eq!(
            canonical_windows_str(r"\\?\UNC\server\share\dir\sub\", r"D:\other"),
            r"\\server\share\dir\sub"
        );
        assert_eq!(canonical_windows_str(r"c:\", r"D:\other"), r"C:\");
        assert_eq!(
            canonical_windows_str(r"..\..\foo", r"c:\Dev\a\b"),
            r"C:\Dev\foo"
        );
        assert_eq!(
            canonical_windows_str(r"..\..\..\..", r"c:\Dev\a"),
            r"C:\"
        );
    }

    #[test]
    fn windows_preserves_non_drive_display_case() {
        assert_eq!(
            canonical_windows_str(r"c:\Dev\Warmstart_Workspaces\ws1", r"C:\"),
            r"C:\Dev\Warmstart_Workspaces\ws1"
        );
    }

    #[test]
    fn windows_same_and_within_path() {
        let cwd = r"C:\Dev";
        assert!(same_windows_str(
            r"c:/dev/warmstart_workspaces/ws1",
            r"\\?\C:\Dev\WARMSTART_WORKSPACES\ws1\",
            cwd
        ));
        assert!(!same_windows_str(
            r"C:\Dev\warmstart_workspaces\ws1",
            r"C:\Dev\warmstart_workspaces\ws10",
            cwd
        ));
        assert!(within_windows_str(
            r"c:\Dev\warmstart_workspaces\ws1",
            r"C:\dev\warmstart_workspaces\ws1\src\lib.rs",
            cwd
        ));
        assert!(within_windows_str(
            r"C:\Dev\warmstart_workspaces\ws1",
            r"c:/dev/warmstart_workspaces/ws1/",
            cwd
        ));
        assert!(!within_windows_str(
            r"C:\Dev\warmstart_workspaces\ws1",
            r"C:\Dev\warmstart_workspaces\ws10",
            cwd
        ));
        assert!(within_windows_str(r"C:\", r"c:\Dev\x", cwd));
        assert!(within_windows_str(
            r"\\?\UNC\srv\share\root",
            r"\\SRV\share\root\child",
            cwd
        ));
    }

    #[test]
    fn unix_case_sensitivity_and_boundaries() {
        let cwd = "/home/user";
        assert_eq!(canonical_unix_str("/Dev/a/./b/../c/", cwd), "/Dev/a/c");
        assert_eq!(canonical_unix_str("foo/bar", cwd), "/home/user/foo/bar");
        assert!(!same_unix_str("/Dev", "/dev", cwd));
        assert!(same_unix_str("/Dev/ws1/", "/Dev/ws1", cwd));
        assert!(within_unix_str("/Dev/ws1", "/Dev/ws1/src", cwd));
        assert!(!within_unix_str("/Dev/ws1", "/Dev/ws10", cwd));
        assert!(!within_unix_str("/Dev/ws1", "/dev/ws1/src", cwd));
        assert!(within_unix_str("/", "/any/path", cwd));
    }

    #[test]
    fn lexical_windows_and_posix_normalization() {
        // Exact regression case from LoomFS live cutover (lowercase drive preserved verbatim).
        assert_eq!(
            normalize_windows_lexical(r"c:\Dev\warmstart\../warmstart_loomfs_workspaces"),
            r"c:\Dev\warmstart_loomfs_workspaces"
        );
        assert_eq!(
            normalize_windows_lexical(r"C:\Dev\warmstart\.\sub\..\../warmstart_loomfs_workspaces/"),
            r"C:\Dev\warmstart_loomfs_workspaces"
        );
        assert_eq!(
            normalize_windows_lexical("c:/Dev/./warmstart/sub/../pool//ws1"),
            r"c:\Dev\warmstart\pool\ws1"
        );
        assert_eq!(normalize_windows_lexical(r"c:\..\..\.."), r"c:\");
        assert_eq!(normalize_windows_lexical(r"c:../foo/./bar"), r"c:..\foo\bar");
        assert_eq!(
            normalize_windows_lexical(r"../warmstart_loomfs_workspaces/./ws1"),
            r"..\warmstart_loomfs_workspaces\ws1"
        );
        assert_eq!(normalize_windows_lexical(r"./."), ".");
        assert_eq!(normalize_windows_lexical(""), "");
        assert_eq!(
            normalize_windows_lexical(r"\\server\share\a\.\b\..\c/d"),
            r"\\server\share\a\c\d"
        );
        assert_eq!(
            normalize_windows_lexical(r"\\server\share\a\.."),
            r"\\server\share\"
        );
        assert_eq!(normalize_windows_lexical(r"\\server\share"), r"\\server\share");
        assert_eq!(
            normalize_windows_lexical(r"\\?\c:\Dev\warmstart\../warmstart_loomfs_workspaces"),
            r"\\?\c:\Dev\warmstart_loomfs_workspaces"
        );
        assert_eq!(
            normalize_windows_lexical(r"\\?\UNC\Server\Share\a/./b/../c"),
            r"\\?\UNC\Server\Share\a\c"
        );
        assert_eq!(
            normalize_windows_lexical(r"\\.\pipe\loomfs-daemon"),
            r"\\.\pipe\loomfs-daemon"
        );

        assert_eq!(
            normalize_posix_lexical("/home/user/warmstart/../warmstart_loomfs_workspaces"),
            "/home/user/warmstart_loomfs_workspaces"
        );
        assert_eq!(normalize_posix_lexical("/a/./b/../c/"), "/a/c");
        assert_eq!(normalize_posix_lexical("/../../x"), "/x");
        assert_eq!(normalize_posix_lexical("../a/./b/../c"), "../a/c");
        assert_eq!(normalize_posix_lexical("./."), ".");
        assert_eq!(normalize_posix_lexical(""), "");
    }

    #[test]
    fn host_api_smoke() {
        let cwd = std::env::current_dir().expect("cwd");
        assert!(same_path(&cwd, &cwd));
        let child = cwd.join("src");
        assert!(within_path(&cwd, &child));
        assert_eq!(canonical_path(cwd.join(".")), canonical_path(&cwd));
        assert_eq!(
            normalize_lexical_path(cwd.join(".").join("sub").join("..")),
            normalize_lexical_path(&cwd)
        );
    }
}
