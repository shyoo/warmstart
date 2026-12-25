use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::command::{checked, text_line};
use crate::git::{branch_ref, branch_revisions, is_ancestor, require_revision};
use crate::{
    rescue_message, GitBackend, Rescue, Result, VcsBackend, VcsError, WorkspaceChanges,
    WorkspaceEntry,
};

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

fn read_revision(cwd: &Path, revset: &str, snapshot: bool) -> Result<Revision> {
    let mut rows: Vec<Revision> = json_lines(jj(
        cwd,
        snapshot,
        &["log", "--no-graph", "-r", revset, "-T", REVISION],
    )?)?;
    if rows.len() != 1 {
        return Err(VcsError::Message(format!(
            "{revset} must resolve to a single jj change"
        )));
    }
    Ok(rows.remove(0))
}

/// Jujutsu 0.46+ using a colocated Git store.
#[derive(Debug, Default, Clone, Copy)]
pub struct JjBackend;

impl JjBackend {
    pub fn init_colocated(&self, root: &Path, target: &str) -> Result<()> {
        branch_ref(root, target)?;
        if root.join(".jj").try_exists()? {
            jj(root, true, &["git", "import"])?;
        } else {
            jj(root, true, &["git", "init", "--colocate", "."])?;
        }
        jj(
            root,
            false,
            &[
                "config",
                "set",
                "--repo",
                r#"revset-aliases."trunk()""#,
                &serde_json::to_string(target)?,
            ],
        )?;
        Ok(())
    }
}

impl VcsBackend for JjBackend {
    fn add_workspace(&self, root: &Path, path: &Path, base: &str) -> Result<()> {
        let sha = require_revision(root, base)?;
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
                &require_revision(root, base)?,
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
            jj(path, true, &["new", &require_revision(path, base)?])?;
            jj(path, true, &["bookmark", "create", "-r", "@", "--", branch])?;
        } else {
            // A quoted bookmark revset detects divergent bookmarks rather than trusting a Git ref.
            let rev = serde_json::to_string(branch)?;
            let target = read_revision(path, &rev, true)?;
            require_revision(path, &reference)?;
            if !target.immutable && target.bookmarks == [branch] {
                jj(path, true, &["edit", &target.sha])?;
            } else {
                jj(path, true, &["new", &target.sha])?;
                jj(path, true, &["bookmark", "set", "-r", "@", "--", branch])?;
            }
        }
        Ok(())
    }

    fn catch_up_empty_branch(&self, path: &Path, branch: &str, base: &str) -> Result<()> {
        let wc = read_revision(path, "@", true)?;
        if wc.immutable
            || wc.bookmarks != [branch]
            || !wc.description.trim().is_empty()
            || !wc.files.is_empty()
        {
            return Ok(());
        }
        let parent = read_revision(path, "@-", false)?;
        let base = require_revision(path, base)?;
        if parent.sha != base && is_ancestor(path, &parent.sha, &base)? {
            jj(path, true, &["rebase", "-r", "@", "-d", &base])?;
        }
        Ok(())
    }

    fn detach_workspace(&self, path: &Path, base: &str) -> Result<()> {
        jj(path, true, &["new", &require_revision(path, base)?])?;
        Ok(())
    }

    fn rescue_dirty(&self, path: &Path, _destination: &str) -> Result<Option<Rescue>> {
        // Snapshot the working copy. jj already keeps edits in its change, with the task bookmark
        // following snapshots. A detached change stays discoverable by its rescue description.
        let wc = read_revision(path, "@", true)?;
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
