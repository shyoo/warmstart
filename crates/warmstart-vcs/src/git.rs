use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use crate::command::{checked, path_from_bytes, run, text_line};
use crate::{
    rescue_message, RecentCommit, Rescue, Result, VcsBackend, VcsError, WorkspaceChanges,
    WorkspaceEntry,
};

/// Run Git directly with a scrubbed environment, returning stdout verbatim.
pub fn git(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Result<Vec<u8>> {
    checked("git", cwd, args)
}

#[derive(Debug)]
pub struct StatusEntry {
    pub index: u8,
    pub worktree: u8,
    pub path: PathBuf,
    pub renamed_from: Option<PathBuf>,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        (self.index, self.worktree) == (b'?', b'?')
    }
}

fn parse_status(raw: &[u8]) -> Result<Vec<StatusEntry>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let malformed = || VcsError::Message("invalid Git porcelain v1 status".into());
    let mut fields = raw
        .strip_suffix(b"\0")
        .ok_or_else(malformed)?
        .split(|b| *b == 0);
    let mut entries = Vec::new();
    while let Some(field) = fields.next() {
        let [index, worktree, b' ', path @ ..] = field else {
            return Err(malformed());
        };
        // In porcelain -z the destination precedes the source, with each name NUL-terminated.
        let renamed_from = if [*index, *worktree].iter().any(|b| matches!(b, b'R' | b'C')) {
            Some(path_from_bytes(fields.next().ok_or_else(malformed)?)?)
        } else {
            None
        };
        entries.push(StatusEntry {
            index: *index,
            worktree: *worktree,
            path: path_from_bytes(path)?,
            renamed_from,
        });
    }
    Ok(entries)
}

fn parse_worktrees(raw: &[u8]) -> Result<Vec<WorkspaceEntry>> {
    let mut entries: Vec<WorkspaceEntry> = Vec::new();
    for field in raw.split(|b| *b == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            entries.push(WorkspaceEntry {
                path: path_from_bytes(path)?,
                branch: None,
            });
        } else if let (Some(name), Some(entry)) = (
            field.strip_prefix(b"branch refs/heads/"),
            entries.last_mut(),
        ) {
            entry.branch = Some(String::from_utf8(name.to_vec())?);
        }
    }
    Ok(entries)
}

pub(crate) fn branch_ref(cwd: &Path, branch: &str) -> Result<String> {
    // Validate the full ref without Git's special @{-1} branch shorthand expansion.
    if branch.starts_with('-') || branch == "HEAD" || branch == "@" {
        return Err(VcsError::Message(format!("invalid branch name: {branch}")));
    }
    let full = format!("refs/heads/{branch}");
    git(cwd, &["check-ref-format", &full])?;
    Ok(full)
}

pub(crate) fn revision(cwd: &Path, rev: &str) -> Result<Option<String>> {
    let raw = run(
        "git",
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
        Some(1),
    )?;
    raw.map(text_line).transpose()
}

pub(crate) fn require_revision(cwd: &Path, rev: &str) -> Result<String> {
    revision(cwd, rev)?
        .ok_or_else(|| VcsError::Message(format!("{rev} does not resolve to a commit")))
}

pub(crate) fn branch_revisions(
    cwd: &Path,
    branch: &str,
    target: &str,
    also: &[&str],
) -> Result<(String, Vec<String>)> {
    let head = require_revision(cwd, &branch_ref(cwd, branch)?)?;
    let mut excluded = Vec::new();
    branch_ref(cwd, target)?;
    for name in [
        format!("refs/heads/{target}"),
        format!("refs/remotes/origin/{target}"),
    ] {
        excluded.extend(revision(cwd, &name)?);
    }
    if excluded.is_empty() {
        return Err(VcsError::Message(format!(
            "neither {target} nor origin/{target} resolves"
        )));
    }
    for name in also {
        if *name != branch && *name != format!("refs/heads/{branch}") {
            excluded.extend(revision(cwd, name)?);
        }
    }
    excluded.sort_unstable();
    excluded.dedup();
    Ok((head, excluded))
}

pub(crate) fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    Ok(run(
        "git",
        cwd,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        Some(1),
    )?
    .is_some())
}

/// Return unlanded commits on `HEAD` relative to `target` (or default trunk refs) in newest-first order.
/// Read-only and returns an empty list when no base ref or `HEAD` resolves.
pub fn recent_branch_commits(
    cwd: &Path,
    target: Option<&str>,
    limit: usize,
) -> Result<Vec<RecentCommit>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    if revision(cwd, "HEAD")?.is_none() {
        return Ok(Vec::new());
    }
    let candidates: Vec<String> = match target.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => {
            branch_ref(cwd, t)?;
            vec![format!("refs/remotes/origin/{t}"), format!("refs/heads/{t}")]
        }
        None => vec![
            "refs/remotes/origin/HEAD".to_string(),
            "refs/heads/main".to_string(),
            "refs/heads/master".to_string(),
        ],
    };
    let mut base = None;
    for cand in candidates {
        if revision(cwd, &cand)?.is_some() {
            base = Some(cand);
            break;
        }
    }
    let Some(base) = base else {
        return Ok(Vec::new());
    };
    let raw = git(
        cwd,
        &[
            "log",
            "--no-merges",
            &format!("--max-count={limit}"),
            "--format=%h%x09%s",
            &format!("{base}..HEAD"),
        ],
    )?;
    let text = String::from_utf8(raw)?;
    let mut commits = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some((sha, subject)) = line.split_once('\t') {
            commits.push(RecentCommit {
                short_sha: sha.trim().to_string(),
                subject: subject.trim().to_string(),
            });
        }
    }
    Ok(commits)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct GitBackend;

impl GitBackend {
    pub fn status(&self, path: &Path) -> Result<Vec<StatusEntry>> {
        parse_status(&git(
            path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )?)
    }

    fn require_idle_index(&self, path: &Path) -> Result<()> {
        let raw = git(path, &["rev-parse", "--absolute-git-dir"])?;
        let git_dir = path_from_bytes(raw.strip_suffix(b"\n").unwrap_or(&raw))?;
        for marker in [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "sequencer",
        ] {
            if git_dir.join(marker).try_exists()? {
                return Err(VcsError::Message(format!(
                    "finish or abort the Git operation in {} before reusing it",
                    path.display()
                )));
            }
        }
        if !git(path, &["ls-files", "--unmerged", "-z"])?.is_empty() {
            return Err(VcsError::Message(format!(
                "resolve the unmerged index in {} before reusing it",
                path.display()
            )));
        }
        Ok(())
    }
}

impl VcsBackend for GitBackend {
    fn is_valid_workspace(&self, path: &Path) -> bool {
        path.join(".git").try_exists().unwrap_or(false)
    }

    fn prune_stale_workspace(&self, root: &Path, _path: &Path) -> Result<()> {
        let _ = git(root, &["worktree", "prune"]);
        Ok(())
    }

    fn add_workspace(&self, root: &Path, path: &Path, base: &str) -> Result<()> {
        let path = std::path::absolute(path)?;
        let sha = require_revision(root, base)?;
        git(
            root,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                OsStr::new("--"),
                path.as_os_str(),
                OsStr::new(&sha),
            ],
        )?;
        Ok(())
    }

    fn list_workspaces(&self, root: &Path) -> Result<Vec<WorkspaceEntry>> {
        parse_worktrees(&git(root, &["worktree", "list", "--porcelain", "-z"])?)
    }

    fn current_branch(&self, path: &Path) -> Result<Option<String>> {
        let output = run("git", path, &["symbolic-ref", "--quiet", "HEAD"], Some(1))?;
        output
            .map(|raw| {
                let name = text_line(raw)?;
                name.strip_prefix("refs/heads/")
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        VcsError::Message(format!("HEAD points outside refs/heads: {name}"))
                    })
            })
            .transpose()
    }

    fn changes(&self, path: &Path) -> Result<WorkspaceChanges> {
        let mut changes = WorkspaceChanges::default();
        for entry in self.status(path)? {
            if entry.is_untracked() {
                changes.untracked_files.push(entry.path);
            } else {
                changes.dirty_files.push(entry.path);
            }
        }
        Ok(changes)
    }

    fn branch_exists(&self, root: &Path, branch: &str) -> Result<bool> {
        Ok(revision(root, &branch_ref(root, branch)?)?.is_some())
    }

    fn create_branch(&self, root: &Path, branch: &str, base: &str) -> Result<()> {
        branch_ref(root, branch)?;
        git(
            root,
            &[
                "branch",
                "--no-track",
                "--",
                branch,
                &require_revision(root, base)?,
            ],
        )?;
        Ok(())
    }

    fn switch_branch(&self, path: &Path, branch: &str, create_from: Option<&str>) -> Result<()> {
        branch_ref(path, branch)?;
        if let Some(base) = create_from {
            git(
                path,
                &[
                    "switch",
                    "--no-track",
                    "-c",
                    branch,
                    &require_revision(path, base)?,
                ],
            )?;
        } else {
            git(path, &["switch", "--no-guess", "--", branch])?;
        }
        Ok(())
    }

    fn catch_up_empty_branch(&self, path: &Path, branch: &str, base: &str) -> Result<()> {
        let base = require_revision(path, base)?;
        let head = require_revision(path, &branch_ref(path, branch)?)?;
        if self.current_branch(path)?.as_deref() == Some(branch)
            && head != base
            && self.status(path)?.is_empty()
            && is_ancestor(path, &head, &base)?
        {
            git(path, &["merge", "--ff-only", "--", &base])?;
        }
        Ok(())
    }

    fn detach_workspace(&self, path: &Path, base: &str) -> Result<()> {
        git(
            path,
            &["switch", "--detach", "--", &require_revision(path, base)?],
        )?;
        Ok(())
    }

    fn rescue_dirty(&self, path: &Path, destination: &str) -> Result<Option<Rescue>> {
        self.require_idle_index(path)?;
        let files = self.status(path)?.len();
        if files == 0 {
            return Ok(None);
        }
        let rescue = if let Some(branch) = self.current_branch(path)? {
            git(path, &["add", "-A"])?;
            // Attribute the rescue to Warmstart even in a repository without an author configured.
            git(
                path,
                &[
                    "-c",
                    "user.name=Warmstart",
                    "-c",
                    "user.email=warmstart@localhost",
                    "commit",
                    "--no-verify",
                    "--no-gpg-sign",
                    "-m",
                    &rescue_message(files),
                ],
            )?;
            Rescue::Commit {
                branch: Some(branch),
                sha: require_revision(path, "HEAD")?,
                files,
            }
        } else {
            let label =
                format!("warmstart: {files} file(s) left in {path:?} before {destination:?}");
            git(
                path,
                &["stash", "push", "--include-untracked", "-m", &label],
            )?;
            // The stash ref is shared with other slots. Read the entry for this slot by its subject.
            let listing = text_line(git(path, &["stash", "list", "--format=%H%x00%gs"])?)?;
            let subject = format!(": {label}");
            let sha = listing
                .lines()
                .filter_map(|line| line.split_once('\0'))
                .find(|(_, name)| name.ends_with(&subject))
                .map(|(sha, _)| sha.to_owned())
                .ok_or_else(|| {
                    VcsError::Message("Git did not record the detached slot's stash".into())
                })?;
            Rescue::Stash { sha, files }
        };
        if !self.status(path)?.is_empty() {
            return Err(VcsError::Message(format!(
                "{} still has edits after rescue",
                path.display()
            )));
        }
        Ok(Some(rescue))
    }

    fn landed_ref(&self, path: &Path, target: &str) -> Result<String> {
        branch_ref(path, target)?;
        if revision(path, &format!("refs/remotes/origin/{target}"))?.is_some() {
            Ok(format!("origin/{target}"))
        } else {
            Ok(target.into())
        }
    }

    fn commits_only_on(
        &self,
        path: &Path,
        branch: &str,
        target: &str,
        also: &[&str],
    ) -> Result<usize> {
        let (head, excluded) = branch_revisions(path, branch, target, also)?;
        let mut args = vec!["rev-list", "--count", head.as_str(), "--not"];
        args.extend(excluded.iter().map(String::as_str));
        let count = text_line(git(path, &args)?)?;
        count
            .parse()
            .map_err(|_| VcsError::Message(format!("invalid Git commit count: {count}")))
    }
}

/// Check whether every non-merge commit in `target..branch` is already present on `target` by
/// Git patch-id equivalence (`git cherry`).
///
/// Read-only. Returns:
/// - `Ok(Some(true))` when there is at least one `-` (matched) commit, zero `+` (unique) commits,
///   and no merge commits in `target..branch`.
/// - `Ok(Some(false))` when any commit is unique (`+`) or `target..branch` contains a merge commit.
/// - `Ok(None)` when `target..branch` contains no non-merge commits.
pub fn branch_commits_equivalent_to(
    cwd: &Path,
    branch: &str,
    target: &str,
) -> Result<Option<bool>> {
    let branch_sha = require_revision(cwd, &branch_ref(cwd, branch)?)?;
    let target_sha = require_revision(cwd, &branch_ref(cwd, target)?)?;
    if branch_sha == target_sha {
        return Ok(None);
    }
    let range = format!("{target_sha}..{branch_sha}");
    let merge_count_raw = text_line(git(cwd, &["rev-list", "--merges", "--count", &range])?)?;
    let merge_count: usize = merge_count_raw
        .parse()
        .map_err(|_| VcsError::Message(format!("invalid Git merge count: {merge_count_raw}")))?;
    if merge_count > 0 {
        return Ok(Some(false));
    }
    let output = String::from_utf8_lossy(&git(cwd, &["cherry", &target_sha, &branch_sha])?)
        .into_owned();
    let mut matched = 0usize;
    let mut unique = 0usize;
    for line in output.lines() {
        if line.starts_with("- ") {
            matched += 1;
        } else if line.starts_with("+ ") {
            unique += 1;
        }
    }
    if unique > 0 {
        Ok(Some(false))
    } else if matched > 0 {
        Ok(Some(true))
    } else {
        Ok(None)
    }
}
