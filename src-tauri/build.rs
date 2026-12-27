use std::path::Path;
use std::process::Command;

fn is_semver(value: &str) -> bool {
    let mut rest = value;
    if let Some((before_build, build)) = rest.split_once('+') {
        if build.is_empty()
            || !build
                .split('.')
                .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            return false;
        }
        rest = before_build;
    }
    if let Some((core, pre)) = rest.split_once('-') {
        if pre.is_empty()
            || !pre
                .split('.')
                .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            return false;
        }
        rest = core;
    }
    let mut parts = rest.split('.');
    let (Some(maj), Some(min), Some(pat), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [maj, min, pat]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn version_from_describe(raw: &str) -> Option<String> {
    let mut rest = raw.trim();
    let dirty = rest.ends_with("-dirty");
    if dirty {
        rest = &rest[..rest.len() - "-dirty".len()];
    }
    let (head, sha) = rest.rsplit_once("-g")?;
    if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (raw_tag, count_str) = head.rsplit_once('-')?;
    let count: u64 = count_str.parse().ok()?;
    let tag = raw_tag.strip_prefix('v').unwrap_or(raw_tag);
    if !is_semver(tag) || tag.contains('+') {
        return None;
    }
    let mut meta = Vec::new();
    if count > 0 {
        meta.push(count_str.to_string());
        meta.push(format!("g{sha}"));
    }
    if dirty {
        meta.push("dirty".to_string());
    }
    if meta.is_empty() {
        Some(tag.to_string())
    } else {
        Some(format!("{tag}+{}", meta.join(".")))
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(cwd).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn resolve_version() -> String {
    println!("cargo:rerun-if-env-changed=WARMSTART_VERSION");
    if let Ok(raw) = std::env::var("WARMSTART_VERSION") {
        let trimmed = raw.trim();
        let ver = trimmed.strip_prefix('v').unwrap_or(trimmed);
        if !ver.is_empty() && is_semver(ver) {
            return ver.to_string();
        }
    }

    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    if let Some(git_dir_str) = git_stdout(&manifest_dir, &["rev-parse", "--git-dir"]) {
        let git_dir = Path::new(&git_dir_str);
        let resolved = if git_dir.is_absolute() {
            git_dir.to_path_buf()
        } else {
            manifest_dir.join(git_dir)
        };
        let head = resolved.join("HEAD");
        if head.exists() {
            println!("cargo:rerun-if-changed={}", head.display());
            if let Ok(head_contents) = std::fs::read_to_string(&head) {
                if let Some(sym) = head_contents.trim().strip_prefix("ref: ") {
                    let ref_path = resolved.join(sym.trim());
                    if ref_path.exists() {
                        println!("cargo:rerun-if-changed={}", ref_path.display());
                    }
                }
            }
        }
        let packed = resolved.join("packed-refs");
        if packed.exists() {
            println!("cargo:rerun-if-changed={}", packed.display());
        }
    }

    if let Some(described) = git_stdout(
        &manifest_dir,
        &["describe", "--tags", "--match", "v*", "--long", "--dirty"],
    ) {
        if let Some(v) = version_from_describe(&described) {
            return v;
        }
    }

    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    if let Some(sha) = git_stdout(&manifest_dir, &["rev-parse", "--short", "HEAD"]) {
        return format!("{pkg}+g{sha}");
    }
    pkg
}

fn main() {
    let app_version = resolve_version();
    println!("cargo:rustc-env=WARMSTART_APP_VERSION={app_version}");
    tauri_build::build()
}
