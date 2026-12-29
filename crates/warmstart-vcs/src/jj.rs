use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::command::{checked, text_line};
use crate::git::{branch_ref, branch_revisions, is_ancestor, require_revision};
use crate::{
    rescue_message, GitBackend, Rescue, Result, VcsBackend, VcsError, WorkspaceChanges,
    WorkspaceEntry,
};

const JUNCTION_EXCLUDE_HEADER: &str =
    "# Warmstart: exclude Windows directory junctions so jj can snapshot the working copy";

/// Append missing `/<rel>` patterns (without trailing slashes) to `<git_common_dir>/info/exclude`.
/// Returns the newly added patterns; repeated calls are idempotent.
pub fn ensure_git_info_excludes(git_common_dir: &Path, rel_paths: &[String]) -> Result<Vec<String>> {
    if rel_paths.is_empty() {
        return Ok(Vec::new());
    }
    let info_dir = git_common_dir.join("info");
    let exclude_path = info_dir.join("exclude");
    let existing_raw = match fs::read_to_string(&exclude_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let existing_lines: HashSet<String> = existing_raw
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    let mut seen: HashSet<String> = HashSet::new();
    let mut added: Vec<String> = Vec::new();
    for raw in rel_paths {
        let normalized = raw
            .replace('\\', "/")
            .trim()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();
        if normalized.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        let anchored = format!("/{normalized}");
        if existing_lines.contains(&anchored) || existing_lines.contains(&normalized) {
            continue;
        }
        added.push(anchored);
    }

    if added.is_empty() {
        return Ok(Vec::new());
    }

    fs::create_dir_all(&info_dir)?;
    let mut updated = existing_raw;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !updated.contains(JUNCTION_EXCLUDE_HEADER) {
        if !updated.is_empty() {
            updated.push('\n');
        }
        updated.push_str(JUNCTION_EXCLUDE_HEADER);
        updated.push('\n');
    }
    for pattern in &added {
        updated.push_str(pattern);
        updated.push('\n');
    }
    fs::write(&exclude_path, updated)?;
    Ok(added)
}

#[cfg(windows)]
fn git_check_ignored(root: &Path, rel_paths: &[String]) -> Result<HashSet<String>> {
    use std::io::Write;
    use std::process::Stdio;

    if rel_paths.is_empty() {
        return Ok(HashSet::new());
    }
    let mut child = crate::command::command("git", root)?
        .args(["check-ignore", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        for rel in rel_paths {
            stdin.write_all(rel.as_bytes())?;
            stdin.write_all(&[0])?;
        }
    }
    let output = child.wait_with_output()?;
    // git check-ignore exits 0 when matches found, 1 when none matched, >1 on error.
    match output.status.code() {
        Some(0) | Some(1) => {}
        _ => {
            return Err(VcsError::Command {
                program: "git",
                operation: "check-ignore".into(),
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim_end().into(),
            });
        }
    }
    let mut ignored = HashSet::new();
    for chunk in output.stdout.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(chunk).replace('\\', "/");
        ignored.insert(s.trim_end_matches('/').to_string());
    }
    Ok(ignored)
}

#[cfg(windows)]
fn git_tracked_paths(root: &Path, rel_paths: &[String]) -> Result<HashSet<String>> {
    if rel_paths.is_empty() {
        return Ok(HashSet::new());
    }
    let mut args: Vec<&OsStr> = vec![OsStr::new("ls-files"), OsStr::new("-z"), OsStr::new("--")];
    args.extend(rel_paths.iter().map(OsStr::new));
    let raw = checked("git", root, &args)?;
    let mut tracked = HashSet::new();
    for chunk in raw.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(chunk).replace('\\', "/");
        tracked.insert(s.trim_end_matches('/').to_string());
    }
    Ok(tracked)
}

/// Detect untracked Windows NTFS directory junctions inside `root` (depth <= 8, skipping `.git`,
/// `.jj`, and gitignored regular directories) and exclude them without trailing slashes in
/// `<git-common-dir>/info/exclude` so `jj 0.46+` does not crash snapshotting them (t1699).
#[cfg(windows)]
pub fn prepare_windows_junction_excludes(root: &Path) -> Result<Vec<String>> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const JUNCTION_MASK: u32 = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    const MAX_DEPTH: usize = 8;

    let raw_common = text_line(checked("git", root, &["rev-parse", "--git-common-dir"])?)?;
    let common_path = PathBuf::from(&raw_common);
    let git_common_dir = if common_path.is_absolute() {
        common_path
    } else {
        root.join(common_path)
    };

    let mut junction_candidates: Vec<String> = Vec::new();
    let mut queue: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((dir, rel_prefix, depth)) = queue.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut regular_subdirs: Vec<(PathBuf, String)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == ".jj" {
                continue;
            }
            let full = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            if (meta.file_attributes() & JUNCTION_MASK) == JUNCTION_MASK {
                junction_candidates.push(rel);
                continue;
            }
            if meta.is_dir() && depth < MAX_DEPTH {
                regular_subdirs.push((full, rel));
            }
        }
        if !regular_subdirs.is_empty() {
            let check_list: Vec<String> = regular_subdirs.iter().map(|(_, r)| r.clone()).collect();
            let ignored = git_check_ignored(root, &check_list)?;
            for (sub_path, sub_rel) in regular_subdirs {
                if !ignored.contains(&sub_rel) {
                    queue.push((sub_path, sub_rel, depth + 1));
                }
            }
        }
    }

    if junction_candidates.is_empty() {
        return Ok(Vec::new());
    }
    junction_candidates.sort();
    junction_candidates.dedup();
    let tracked = git_tracked_paths(root, &junction_candidates)?;
    let untracked: Vec<String> = junction_candidates
        .into_iter()
        .filter(|rel| !tracked.contains(rel))
        .collect();
    ensure_git_info_excludes(&git_common_dir, &untracked)
}

#[cfg(not(windows))]
pub fn prepare_windows_junction_excludes(_root: &Path) -> Result<Vec<String>> {
    Ok(Vec::new())
}

const WORKSPACES: &str = r#""{\"root\":" ++ if(self.root(), json(stringify(self.root())), "null")
    ++ ",\"name\":" ++ json(self.name())
    ++ ",\"bookmarks\":" ++ json(self.target().local_bookmarks().map(|b| b.name())) ++ "}\n""#;
const REVISION: &str = r#""{\"sha\":" ++ json(commit_id)
    ++ ",\"bookmarks\":" ++ json(local_bookmarks.map(|b| b.name()))
    ++ ",\"description\":" ++ json(description) ++ ",\"immutable\":"
    ++ if(immutable, "true", "false") ++ ",\"files\":["
    ++ diff.files().map(|f| "{\"status\":" ++ json(f.status()) ++ ",\"path\":" ++ json(f.path()) ++ "}").join(",")
    ++ "]}\n""#;

#[derive(Deserialize)]
struct Workspace {
    root: Option<PathBuf>,
    name: String,
    bookmarks: Vec<String>,
}

#[derive(Deserialize)]
struct Revision {
    sha: String,
    bookmarks: Vec<String>,
    description: String,
    immutable: bool,
    files: Vec<ChangedFile>,
}

#[derive(Deserialize)]
struct ChangedFile {
    status: String,
    path: PathBuf,
}

fn jj(cwd: &Path, snapshot: bool, args: &[impl AsRef<OsStr>]) -> Result<Vec<u8>> {
    let mut command = vec![OsStr::new("--no-pager"), OsStr::new("--color=never")];
    if !snapshot {
        command.push(OsStr::new("--ignore-working-copy"));
    }
    command.extend(args.iter().map(AsRef::as_ref));
    checked("jj", cwd, &command)
}

fn json_lines<T: serde::de::DeserializeOwned>(raw: Vec<u8>) -> Result<Vec<T>> {
    String::from_utf8(raw)?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

fn is_stale_working_copy_error(err: &VcsError) -> bool {
    matches!(
        err,
        VcsError::Command {
            program: "jj",
            stderr,
            ..
        } if stderr.contains("The working copy is stale")
            && stderr.contains("workspace update-stale")
    )
}

fn jj_recovering_stale(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Result<Vec<u8>> {
    match jj(cwd, true, args) {
        Ok(out) => Ok(out),
        Err(err) if is_stale_working_copy_error(&err) => {
            jj(cwd, true, &["workspace", "update-stale"])?;
            jj(cwd, true, args)
        }
        Err(err) => Err(err),
    }
}

fn read_revision_raw(raw: Vec<u8>, revset: &str) -> Result<Revision> {
    let mut rows: Vec<Revision> = json_lines(raw)?;
    if rows.len() != 1 {
        return Err(VcsError::Message(format!(
            "{revset} must resolve to a single jj change"
        )));
    }
    Ok(rows.remove(0))
}

fn read_revision(cwd: &Path, revset: &str, snapshot: bool) -> Result<Revision> {
    read_revision_raw(
        jj(
            cwd,
            snapshot,
            &["log", "--no-graph", "-r", revset, "-T", REVISION],
        )?,
        revset,
    )
}

fn read_revision_recovering_stale(cwd: &Path, revset: &str) -> Result<Revision> {
    read_revision_raw(
        jj_recovering_stale(cwd, &["log", "--no-graph", "-r", revset, "-T", REVISION])?,
        revset,
    )
}

/// Jujutsu 0.46+ using a colocated Git store.
#[derive(Debug, Default, Clone, Copy)]
pub struct JjBackend;

impl JjBackend {
    pub fn init_colocated(&self, root: &Path, target: &str) -> Result<()> {
        branch_ref(root, target)?;
        let _ = prepare_windows_junction_excludes(root)?;
        if root.join(".jj").try_exists()? {
            jj(root, true, &["git", "import"])?;
        } else {
            jj(root, true, &["git", "init", "--colocate", "."])?;
        }
        let remote_ref = format!("refs/remotes/origin/{target}");
        let origin_target_exists = crate::command::run(
            "git",
            root,
            &["rev-parse", "--verify", "--quiet", &remote_ref],
            Some(1),
        )?
        .is_some();
        let trunk_expr = if origin_target_exists {
            format!("{target}@origin")
        } else {
            target.to_string()
        };
        jj(
            root,
            false,
            &[
                "config",
                "set",
                "--repo",
                r#"revset-aliases."trunk()""#,
                &serde_json::to_string(&trunk_expr)?,
            ],
        )?;
        Ok(())
    }
}

impl VcsBackend for JjBackend {
    fn resolve_revision(&self, root: &Path, rev: &str) -> Result<String> {
        if let Some(sha) = crate::git::revision(root, rev)? {
            return Ok(sha);
        }
        if rev == "HEAD" || rev == "@" {
            let wc = read_revision(root, "@", true)?;
            if !wc.sha.is_empty() && !wc.sha.bytes().all(|b| b == b'0') {
                if let Some(sha) = crate::git::revision(root, &wc.sha)? {
                    return Ok(sha);
                }
            }
        }
        Err(VcsError::Message(format!("{rev} does not resolve to a commit")))
    }

    fn is_valid_workspace(&self, path: &Path) -> bool {
        path.join(".jj").is_dir()
    }

    fn prune_stale_workspace(&self, root: &Path, path: &Path) -> Result<()> {
        if let Some(name) = path.file_name() {
            let _ = jj(
                root,
                false,
                &[OsStr::new("workspace"), OsStr::new("forget"), name],
            );
        }
        // Colocated jj workspaces also register a Git worktree under `.git/worktrees`.
        let _ = crate::git::git(root, &["worktree", "prune"]);
        Ok(())
    }

    fn add_workspace(&self, root: &Path, path: &Path, base: &str) -> Result<()> {
        let sha = self.resolve_revision(root, base)?;
        let path = std::path::absolute(path)?;
        let name = path
            .file_name()
            .ok_or_else(|| VcsError::Message("missing workspace name".into()))?;
        jj(
            root,
            true,
            &[
                OsStr::new("workspace"),
                OsStr::new("add"),
                OsStr::new("--name"),
                name,
                OsStr::new("-r"),
                OsStr::new(&sha),
                OsStr::new("--"),
                path.as_os_str(),
            ],
        )?;
        Ok(())
    }

    fn list_workspaces(&self, root: &Path) -> Result<Vec<WorkspaceEntry>> {
        let rows: Vec<Workspace> =
            json_lines(jj(root, false, &["workspace", "list", "-T", WORKSPACES])?)?;
        rows.into_iter()
            .map(|row| {
                let path = match row.root {
                    Some(path) => path,
                    None => PathBuf::from(text_line(jj(
                        root,
                        false,
                        &["workspace", "root", "--name", &row.name],
                    )?)?),
                };
                Ok(WorkspaceEntry {
                    path,
                    branch: row.bookmarks.into_iter().next(),
                })
            })
            .collect()
    }

    fn current_branch(&self, path: &Path) -> Result<Option<String>> {
        Ok(read_revision(path, "@", false)?
            .bookmarks
            .into_iter()
            .next())
    }

    fn changes(&self, path: &Path) -> Result<WorkspaceChanges> {
        let wc = read_revision(path, "@", true)?;
        let mut changes = WorkspaceChanges::default();
        if wc.description.trim().is_empty() {
            for file in wc.files {
                if file.status == "added" {
                    changes.untracked_files.push(file.path);
                } else {
                    changes.dirty_files.push(file.path);
                }
            }
        }
        Ok(changes)
    }

    fn branch_exists(&self, root: &Path, branch: &str) -> Result<bool> {
        GitBackend.branch_exists(root, branch)
    }

    fn create_branch(&self, root: &Path, branch: &str, base: &str) -> Result<()> {
        branch_ref(root, branch)?;
        jj(
            root,
            false,
            &[
                "bookmark",
                "create",
                "-r",
                &self.resolve_revision(root, base)?,
                "--",
                branch,
            ],
        )?;
        Ok(())
    }

    fn switch_branch(&self, path: &Path, branch: &str, create_from: Option<&str>) -> Result<()> {
        let reference = branch_ref(path, branch)?;
        if let Some(base) = create_from {
            if self.branch_exists(path, branch)? {
                return Err(VcsError::Message(format!(
                    "branch already exists: {branch}"
                )));
            }
            jj_recovering_stale(path, &["new", &self.resolve_revision(path, base)?])?;
            jj(path, true, &["bookmark", "create", "-r", "@", "--", branch])?;
        } else {
            // A quoted bookmark revset detects divergent bookmarks rather than trusting a Git ref.
            let rev = serde_json::to_string(branch)?;
            let target = read_revision_recovering_stale(path, &rev)?;
            require_revision(path, &reference)?;
            if !target.immutable && target.bookmarks == [branch] {
                jj_recovering_stale(path, &["edit", &target.sha])?;
            } else {
                jj_recovering_stale(path, &["new", &target.sha])?;
                jj(path, true, &["bookmark", "set", "-r", "@", "--", branch])?;
            }
        }
        Ok(())
    }

    fn catch_up_empty_branch(&self, path: &Path, branch: &str, base: &str) -> Result<()> {
        let wc = read_revision_recovering_stale(path, "@")?;
        if wc.immutable
            || wc.bookmarks != [branch]
            || !wc.description.trim().is_empty()
            || !wc.files.is_empty()
        {
            return Ok(());
        }
        let parent = read_revision(path, "@-", false)?;
        let base = self.resolve_revision(path, base)?;
        if parent.sha != base
            && !parent.sha.bytes().all(|b| b == b'0')
            && is_ancestor(path, &parent.sha, &base)?
        {
            jj(path, true, &["rebase", "-r", "@", "-d", &base])?;
        }
        Ok(())
    }

    fn detach_workspace(&self, path: &Path, base: &str) -> Result<()> {
        jj_recovering_stale(path, &["new", &self.resolve_revision(path, base)?])?;
        Ok(())
    }

    fn rescue_dirty(&self, path: &Path, _destination: &str) -> Result<Option<Rescue>> {
        // Snapshot the working copy. jj already keeps edits in its change, with the task bookmark
        // following snapshots. A detached change stays discoverable by its rescue description.
        let wc = read_revision_recovering_stale(path, "@")?;
        if wc.files.is_empty() || !wc.description.trim().is_empty() {
            return Ok(None);
        }
        let files = wc.files.len();
        jj(
            path,
            true,
            &["describe", "-r", "@", "-m", &rescue_message(files)],
        )?;
        let updated = read_revision(path, "@", false)?;
        Ok(Some(Rescue::Commit {
            branch: updated.bookmarks.into_iter().next(),
            sha: updated.sha,
            files,
        }))
    }

    fn landed_ref(&self, path: &Path, target: &str) -> Result<String> {
        GitBackend.landed_ref(path, target)
    }

    fn commits_only_on(
        &self,
        path: &Path,
        branch: &str,
        target: &str,
        also: &[&str],
    ) -> Result<usize> {
        let (head, excluded) = branch_revisions(path, branch, target, also)?;
        let ancestors = excluded
            .iter()
            .map(|sha| format!("::{sha}"))
            .collect::<Vec<_>>()
            .join(" | ");
        let revset = format!(r#"::{head} ~ ({ancestors}) ~ (empty() & description(exact:""))"#);
        let output = jj(
            path,
            false,
            &[
                "log",
                "--no-graph",
                "-r",
                &revset,
                "-T",
                r#"commit_id ++ "\n""#,
            ],
        )?;
        Ok(String::from_utf8(output)?.lines().count())
    }
}

#[cfg(test)]
mod tests {
    use super::is_stale_working_copy_error;
    use crate::VcsError;

    fn exit_one() -> std::process::ExitStatus {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "exit 1"])
                .status()
                .unwrap()
        }
        #[cfg(unix)]
        {
            std::process::Command::new("sh")
                .args(["-c", "exit 1"])
                .status()
                .unwrap()
        }
    }

    #[test]
    fn detects_jj_stale_working_copy_error_only() {
        let status = exit_one();
        let stale = VcsError::Command {
            program: "jj",
            operation: "log @".into(),
            status,
            stderr: "Error: The working copy is stale (not updated since operation 3307f1b48259).\nHint: Run `jj workspace update-stale` to update it.".into(),
        };
        assert!(is_stale_working_copy_error(&stale));

        let other_jj = VcsError::Command {
            program: "jj",
            operation: "log @".into(),
            status,
            stderr: "Error: Revision `foo` doesn't exist".into(),
        };
        assert!(!is_stale_working_copy_error(&other_jj));

        let git_err = VcsError::Command {
            program: "git",
            operation: "status".into(),
            status,
            stderr: "The working copy is stale; run jj workspace update-stale".into(),
        };
        assert!(!is_stale_working_copy_error(&git_err));
    }
}
