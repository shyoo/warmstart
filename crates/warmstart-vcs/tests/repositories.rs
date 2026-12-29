use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use warmstart_os::fspath::same_path;
use warmstart_vcs::{
    branch_commits_equivalent_to, commits_only_on, git, guard_origin, landed_ref, origin_refusal,
    push_to_target, recent_branch_commits, GitBackend, JjBackend, OriginAction, OriginApproval,
    PushOutcome, RepoTrust, Rescue, VcsBackend, WorktreePool, RESCUE_TRAILER,
};

static NEXT_REPO: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    sandbox: PathBuf,
    temp: PathBuf,
    repo: PathBuf,
    pool: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        let sandbox = loop {
            let serial = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
            let path = temp.join(format!("wvcs-{}-{serial}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create fixture {}: {error}", path.display()),
            }
        };
        // Strip the extended path prefix on Windows for external CLI arguments.
        let sandbox = warmstart_os::canonical_path(sandbox);
        let fixture = Self {
            repo: sandbox.join("repo"),
            pool: sandbox.join("pool with spaces"),
            sandbox,
            temp,
        };
        fs::create_dir(&fixture.repo).unwrap();
        fs::create_dir(fixture.sandbox.join("empty")).unwrap();
        git_text(&fixture.repo, &["init", "-b", "main", "--template="]);
        for (key, value) in [
            ("user.name", "VCS Test"),
            ("user.email", "vcs-test@example.invalid"),
            ("core.autocrlf", "false"),
            ("status.renames", "true"),
        ] {
            git_text(&fixture.repo, &["config", "--local", key, value]);
        }
        git(
            &fixture.repo,
            &[
                OsStr::new("config"),
                OsStr::new("core.hooksPath"),
                fixture.sandbox.join("empty").as_os_str(),
            ],
        )
        .unwrap();
        fs::write(fixture.repo.join("kept.txt"), "base\n").unwrap();
        fs::write(fixture.repo.join(".gitignore"), "ignored/\n").unwrap();
        commit(&fixture.repo, "initial");
        fixture
    }

    fn bare_remote(&self, name: &str) -> PathBuf {
        let path = self.sandbox.join(name);
        fs::create_dir(&path).unwrap();
        git_text(&path, &["init", "--bare", "-b", "main", "--template="]);
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(resolved) = fs::canonicalize(&self.sandbox) {
            assert!(resolved
                .parent()
                .is_some_and(|parent| same_path(parent, &self.temp)));
            assert!(same_path(&resolved, &self.sandbox));
            let _ = fs::remove_dir_all(resolved);
        }
    }
}

fn git_text(cwd: &Path, args: &[&str]) -> String {
    String::from_utf8(git(cwd, args).unwrap())
        .unwrap()
        .trim_end_matches(['\r', '\n'])
        .into()
}

fn jj_text(cwd: &Path, args: &[&str]) -> String {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    let out = Command::new(warmstart_os::which(exe).expect("jj binary"))
        .current_dir(cwd)
        .args(["--no-pager", "--color=never"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "jj {} failed ({}): {}",
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end_matches(['\r', '\n'])
        .into()
}

fn commit(path: &Path, message: &str) -> String {
    git_text(path, &["add", "-A"]);
    git_text(path, &["commit", "--no-gpg-sign", "-m", message]);
    git_text(path, &["rev-parse", "HEAD"])
}

#[test]
fn porcelain_keeps_both_status_columns_and_exact_names() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    fs::write(repo.join("kept.txt"), "unstaged edit\n").unwrap();
    fs::write(repo.join(" leading space.txt"), "untracked\n").unwrap();
    let raw = git(repo, &["status", "--porcelain", "--untracked-files=all"]).unwrap();
    assert!(raw.starts_with(b" M kept.txt"));
    let entries = GitBackend.status(repo).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!((entries[0].index, entries[0].worktree), (b' ', b'M'));
    assert!(same_path(&entries[0].path, "kept.txt"));
    assert!(entries[1].is_untracked());
    assert!(same_path(&entries[1].path, " leading space.txt"));
    git_text(repo, &["mv", "kept.txt", "renamed.txt"]);
    let entries = GitBackend.status(repo).unwrap();
    assert_eq!((entries[0].index, entries[0].worktree), (b'R', b'M'));
    assert!(same_path(&entries[0].path, "renamed.txt"));
    assert!(same_path(
        entries[0].renamed_from.as_ref().unwrap(),
        "kept.txt"
    ));
}

#[test]
fn landed_ref_uses_remote_tracking_and_ignores_same_named_local_branch() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let remote = fixture.bare_remote("origin.git");
    git_text(repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    assert_eq!(landed_ref(&GitBackend, repo, "main").unwrap(), "main");
    GitBackend
        .create_branch(repo, "origin/main", "HEAD")
        .unwrap();
    assert_eq!(landed_ref(&GitBackend, repo, "main").unwrap(), "main");
    push_to_target(repo, "main", "main", |_| RepoTrust::Own, None).unwrap();
    fs::write(repo.join("local.txt"), "local only\n").unwrap();
    let local = commit(repo, "local main moved");
    assert_eq!(
        landed_ref(&GitBackend, repo, "main").unwrap(),
        "origin/main"
    );
    assert_ne!(
        git_text(repo, &["rev-parse", "refs/remotes/origin/main"]),
        local
    );
}

#[test]
fn only_counts_commits_missing_from_local_remote_and_other_carriers() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let initial = git_text(repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("local.txt"), "local only\n").unwrap();
    let local = commit(repo, "unpushed trunk");
    git_text(repo, &["switch", "-c", "remote-history", &initial]);
    fs::write(repo.join("remote.txt"), "remote only\n").unwrap();
    let remote = commit(repo, "independent remote history");
    git_text(repo, &["update-ref", "refs/remotes/origin/main", &remote]);
    GitBackend
        .create_branch(repo, "empty-task", &local)
        .unwrap();
    assert_eq!(
        commits_only_on(&GitBackend, repo, "empty-task", "main", &[]).unwrap(),
        0
    );
    assert_eq!(
        commits_only_on(&GitBackend, repo, "remote-history", "main", &[]).unwrap(),
        0
    );

    git_text(repo, &["switch", "-c", "task", &local]);
    fs::write(repo.join("task.txt"), "task work\n").unwrap();
    let work = commit(repo, "task work");
    GitBackend
        .create_branch(repo, "other-carrier", &work)
        .unwrap();
    assert_eq!(
        commits_only_on(&GitBackend, repo, "task", "main", &["task", "missing"]).unwrap(),
        1
    );
    assert_eq!(
        commits_only_on(&GitBackend, repo, "task", "main", &["other-carrier"]).unwrap(),
        0
    );
    assert!(commits_only_on(&GitBackend, repo, "task", "missing", &[]).is_err());
    assert!(commits_only_on(&GitBackend, repo, "missing", "main", &[]).is_err());
}

#[test]
fn detects_patch_equivalent_branch_commits_conservatively() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let base = git_text(repo, &["rev-parse", "HEAD"]);

    // Child branch with one commit later cherry-picked onto parent branch.
    git_text(repo, &["switch", "-c", "parent", &base]);
    git_text(repo, &["switch", "-c", "child", &base]);
    fs::write(repo.join("audit.txt"), "audit\n").unwrap();
    let child_sha = commit(repo, "add audit");

    // Equal tip returns None.
    assert_eq!(
        branch_commits_equivalent_to(repo, "child", "child").unwrap(),
        None
    );

    // Before cherry-pick, child commit is unique.
    assert_eq!(
        branch_commits_equivalent_to(repo, "child", "parent").unwrap(),
        Some(false)
    );

    // After cherry-pick onto parent (different SHA, identical patch), returns Some(true).
    git_text(repo, &["switch", "parent"]);
    fs::write(repo.join("other.txt"), "other\n").unwrap();
    commit(repo, "unrelated parent work");
    git_text(repo, &["cherry-pick", &child_sha]);
    assert_eq!(
        branch_commits_equivalent_to(repo, "child", "parent").unwrap(),
        Some(true)
    );

    // Adding a second unique commit on child switches back to Some(false).
    git_text(repo, &["switch", "child"]);
    fs::write(repo.join("extra.txt"), "extra\n").unwrap();
    commit(repo, "extra child work");
    assert_eq!(
        branch_commits_equivalent_to(repo, "child", "parent").unwrap(),
        Some(false)
    );
}

#[test]
fn parks_task_edits_on_branch_and_resumes_them_in_a_different_slot() {
    let fixture = Fixture::new();
    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    assert!(pool.ensure(0, "main").unwrap().is_empty());
    assert!(!fixture.pool.exists());
    let slots = pool.ensure(2, "main").unwrap();
    let (first, second) = (&slots[0], &slots[1]);
    assert!(GitBackend.current_branch(first).unwrap().is_none());
    pool.prepare(1, "warmstart/t1", "main").unwrap();
    assert!(pool.prepare(2, "warmstart/t1", "main").is_err());
    fs::write(first.join("kept.txt"), "edited in first slot\n").unwrap();
    fs::write(first.join("new.txt"), "new in first slot\n").unwrap();
    fs::create_dir(first.join("ignored")).unwrap();
    fs::write(first.join("ignored/cache.txt"), "ignored cache\n").unwrap();
    assert_eq!(pool.ensure(2, "main").unwrap().len(), 2);
    let Some(Rescue::Commit { branch, sha, files }) = pool.park(1, "main").unwrap() else {
        panic!("expected rescue commit");
    };
    assert_eq!(branch.as_deref(), Some("warmstart/t1"));
    assert_eq!(files, 2);
    assert!(git_text(first, &["show", "-s", "--format=%B", &sha]).contains(RESCUE_TRAILER));
    assert!(GitBackend.current_branch(first).unwrap().is_none());
    assert!(GitBackend.status(first).unwrap().is_empty());
    assert!(first.join("ignored/cache.txt").exists());
    assert!(git_text(&fixture.repo, &["stash", "list"]).is_empty());
    pool.prepare(2, "warmstart/t1", "main").unwrap();
    assert!(same_path(second, fixture.pool.join("ws2")));
    assert_eq!(
        fs::read_to_string(second.join("kept.txt")).unwrap(),
        "edited in first slot\n"
    );
    assert_eq!(
        fs::read_to_string(second.join("new.txt")).unwrap(),
        "new in first slot\n"
    );
    assert_eq!(
        git_text(&fixture.repo, &["branch", "--show-current"]),
        "main"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("kept.txt")).unwrap(),
        "base\n"
    );
}

#[test]
fn detached_parking_stashes_edits_and_leaves_trunk_alone() {
    let fixture = Fixture::new();
    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    let slot = pool.ensure(1, "main").unwrap().remove(0);
    fs::write(slot.join("kept.txt"), "detached edit\n").unwrap();
    fs::write(slot.join("new.txt"), "detached addition\n").unwrap();
    let Some(Rescue::Stash { sha, files }) = pool.park(1, "main").unwrap() else {
        panic!("expected stash");
    };
    assert_eq!(files, 2);
    assert_eq!(
        git_text(&slot, &["show", &format!("{sha}:kept.txt")]),
        "detached edit"
    );
    assert_eq!(
        git_text(&slot, &["show", &format!("{sha}^3:new.txt")]),
        "detached addition"
    );
    assert!(GitBackend.status(&slot).unwrap().is_empty());
    pool.prepare(1, "warmstart/t2", "main").unwrap();
    assert!(!slot.join("new.txt").exists());
    assert_eq!(
        git_text(&fixture.repo, &["branch", "--show-current"]),
        "main"
    );
    assert_eq!(
        git_text(&fixture.repo, &["rev-parse", "main"]),
        git_text(&slot, &["rev-parse", "HEAD"])
    );
}

#[test]
fn refuses_to_park_the_project_checkout_even_if_named_like_a_slot() {
    let fixture = Fixture::new();
    let trunk = fixture.sandbox.join("ws1");
    fs::rename(&fixture.repo, &trunk).unwrap();
    let mut pool = WorktreePool::new(&GitBackend, &trunk, &fixture.sandbox).unwrap();
    fs::write(trunk.join("kept.txt"), "operator edit\n").unwrap();
    assert!(pool.ensure(1, "main").is_err());
    assert!(pool.park(1, "main").is_err());
    assert_eq!(
        fs::read_to_string(trunk.join("kept.txt")).unwrap(),
        "operator edit\n"
    );
    assert_eq!(git_text(&trunk, &["branch", "--show-current"]), "main");
}

#[test]
fn parking_leaves_an_interrupted_merge_intact() {
    let fixture = Fixture::new();
    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    let slot = pool.ensure(1, "main").unwrap().remove(0);
    pool.prepare(1, "warmstart/t4", "main").unwrap();
    fs::write(slot.join("kept.txt"), "task side\n").unwrap();
    let task_head = commit(&slot, "task edit");
    fs::write(fixture.repo.join("kept.txt"), "main side\n").unwrap();
    commit(&fixture.repo, "trunk edit");
    assert!(git(&slot, &["merge", "main"]).is_err());
    let conflicts = git(&slot, &["ls-files", "--unmerged"]).unwrap();
    assert!(!conflicts.is_empty());
    let edit = fs::read(slot.join("kept.txt")).unwrap();
    assert!(pool.park(1, "main").is_err());
    assert_eq!(git(&slot, &["ls-files", "--unmerged"]).unwrap(), conflicts);
    assert_eq!(fs::read(slot.join("kept.txt")).unwrap(), edit);
    assert_eq!(git_text(&slot, &["rev-parse", "HEAD"]), task_head);
}

#[test]
fn origin_guard_checks_the_actual_destination_and_requires_matching_confirmation() {
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let fetch = fixture.bare_remote("fetch.git");
    let push = fixture.bare_remote("push.git");
    let fetch_url = fetch.to_str().unwrap();
    let push_url = push.to_str().unwrap();
    assert!(
        origin_refusal(repo, OriginAction::Push, |_| RepoTrust::Unknown, None)
            .unwrap()
            .is_none()
    );
    assert!(guard_origin(repo, OriginAction::PullRequest, |_| RepoTrust::Own, None).is_err());
    git_text(repo, &["remote", "add", "origin", fetch_url]);
    git_text(repo, &["remote", "set-url", "--push", "origin", push_url]);
    let trust = |url: &str| {
        if same_path(url, fetch_url) {
            RepoTrust::from_viewer_permission(Some("MAINTAIN"))
        } else {
            assert!(same_path(url, push_url));
            RepoTrust::from_viewer_permission(Some("WRITE"))
        }
    };
    assert!(origin_refusal(repo, OriginAction::Push, trust, None)
        .unwrap()
        .is_some());
    assert!(origin_refusal(repo, OriginAction::PullRequest, trust, None)
        .unwrap()
        .is_none());
    assert!(origin_refusal(
        repo,
        OriginAction::PullRequest,
        |_| RepoTrust::External,
        None
    )
    .unwrap()
    .is_some());
    let wrong_action = OriginApproval {
        url: push_url,
        action: OriginAction::PullRequest,
    };
    assert!(push_to_target(repo, "main", "main", trust, Some(&wrong_action)).is_err());
    let wrong_destination = OriginApproval {
        url: fetch_url,
        action: OriginAction::Push,
    };
    assert!(push_to_target(repo, "main", "main", trust, Some(&wrong_destination)).is_err());
    assert!(push_to_target(repo, "main", "main", |_| RepoTrust::Unknown, None).is_err());
    assert!(!GitBackend.branch_exists(&push, "main").unwrap());
    let approved = OriginApproval {
        url: push_url,
        action: OriginAction::Push,
    };
    assert_eq!(
        push_to_target(repo, "main", "main", trust, Some(&approved)).unwrap(),
        PushOutcome::Updated {
            commit: git_text(repo, &["rev-parse", "main"])
        }
    );
    assert_eq!(
        push_to_target(repo, "main", "main", trust, Some(&approved)).unwrap(),
        PushOutcome::UpToDate
    );
    assert_eq!(
        git_text(&push, &["rev-parse", "main"]),
        git_text(repo, &["rev-parse", "main"])
    );
    assert!(!GitBackend.branch_exists(&fetch, "main").unwrap());
}

#[test]
fn jj_bookmark_carries_snapshotted_edits_and_empty_change_counts_as_zero() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let fixture = Fixture::new();
    let backend = JjBackend;
    backend.init_colocated(&fixture.repo, "main").unwrap();
    let mut pool = WorktreePool::new(&backend, &fixture.repo, &fixture.pool).unwrap();
    let slots = pool.ensure(2, "main").unwrap();
    assert!(backend.current_branch(&slots[0]).unwrap().is_none());
    pool.prepare(1, "warmstart/t3", "main").unwrap();
    assert_eq!(
        commits_only_on(&backend, &slots[0], "warmstart/t3", "main", &[]).unwrap(),
        0
    );
    assert_eq!(
        backend.current_branch(&slots[0]).unwrap().as_deref(),
        Some("warmstart/t3")
    );
    fs::write(slots[0].join("kept.txt"), "jj working-copy edit\n").unwrap();
    assert_eq!(backend.changes(&slots[0]).unwrap().dirty_files.len(), 1);
    assert!(matches!(
        pool.park(1, "main").unwrap(),
        Some(Rescue::Commit {
            branch: Some(_),
            files: 1,
            ..
        })
    ));
    assert!(backend.current_branch(&slots[0]).unwrap().is_none());
    pool.prepare(2, "warmstart/t3", "main").unwrap();
    assert_eq!(
        fs::read_to_string(slots[1].join("kept.txt")).unwrap(),
        "jj working-copy edit\n"
    );
    assert_eq!(
        commits_only_on(&backend, &slots[1], "warmstart/t3", "main", &[]).unwrap(),
        1
    );
}

#[test]
fn ensure_git_info_excludes_is_idempotent_and_normalizes_slashes() {
    let fixture = Fixture::new();
    let git_dir = fixture.repo.join(".git");
    let first = warmstart_vcs::ensure_git_info_excludes(
        &git_dir,
        &[
            ".agent/".into(),
            ".agents\\".into(),
            "./.codex/".into(),
            ".agent".into(),
        ],
    )
    .unwrap();
    assert_eq!(first, vec!["/.agent", "/.agents", "/.codex"]);

    let second = warmstart_vcs::ensure_git_info_excludes(
        &git_dir,
        &[".agent".into(), "/.agents".into(), ".codex/".into()],
    )
    .unwrap();
    assert!(second.is_empty());

    let content = fs::read_to_string(git_dir.join("info/exclude")).unwrap();
    assert!(content.contains("/.agent\n"));
    assert!(content.contains("/.agents\n"));
    assert!(content.contains("/.codex\n"));
    assert_eq!(content.matches("/.agent").count(), 2); // /.agent and /.agents
}

#[cfg(windows)]
#[test]
fn jj_init_colocated_excludes_valid_and_broken_windows_junctions() {
    if warmstart_os::which("jj.exe").is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let fixture = Fixture::new();
    let repo = &fixture.repo;
    let claude_dir = repo.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(claude_dir.join("skill.md"), "skill\n").unwrap();
    // Trailing-slash patterns reproduce jj 0.46 os error 5 on NTFS junctions (t1699).
    fs::write(repo.join(".gitignore"), ".agent/\n.agents/\n").unwrap();
    git_text(repo, &["add", ".claude/skill.md", ".gitignore"]);
    git_text(repo, &["commit", "-m", "add trailing-slash gitignore"]);

    let dead_target = fixture.sandbox.join("deleted-target");
    fs::create_dir_all(&dead_target).unwrap();
    let mk_junction = |link: &Path, target: &Path| {
        let out = std::process::Command::new("cmd")
            .args([
                "/d",
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .output()
            .expect("mklink /J");
        assert!(out.status.success(), "mklink failed: {:?}", out);
    };
    mk_junction(&repo.join(".agent"), &claude_dir);
    mk_junction(&repo.join(".agents"), &dead_target);
    fs::remove_dir(&dead_target).unwrap();

    let backend = JjBackend;
    backend.init_colocated(repo, "main").unwrap();

    let exclude = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/.agent"), "missing /.agent in {exclude}");
    assert!(exclude.contains("/.agents"), "missing /.agents in {exclude}");

    let status = std::process::Command::new("jj.exe")
        .args(["--no-pager", "--color=never", "status"])
        .current_dir(repo)
        .output()
        .expect("jj status");
    assert!(
        status.status.success(),
        "jj status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(git_text(repo, &["status", "--porcelain"]).is_empty());

    // Remove junctions cleanly before Fixture::drop removes temp dir.
    let _ = fs::remove_dir(repo.join(".agent"));
    let _ = fs::remove_dir(repo.join(".agents"));
}

#[test]
fn jj_worktree_pool_works_with_unborn_git_head() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    let serial = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
    let sandbox = warmstart_os::canonical_path(temp.join(format!("wvcs-u-{}-{serial}", std::process::id())));
    let repo = sandbox.join("repo");
    let pool_dir = sandbox.join("repo_workspaces");
    fs::create_dir_all(repo.join("transient_docs")).unwrap();
    git_text(&repo, &["init"]);
    fs::write(repo.join("transient_docs/plan.md"), "# Overlay FS Plan\n").unwrap();
    // Initialize colocated jj directly with zero git commits or bookmarks (unborn HEAD).
    let init_out = std::process::Command::new(exe)
        .args(["--no-pager", "--color=never", "git", "init", "--colocate", "."])
        .current_dir(&repo)
        .output()
        .expect("jj git init --colocate");
    assert!(
        init_out.status.success(),
        "jj git init --colocate failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    // Snapshot working copy into @ without creating any git commit or bookmark.
    let status_out = std::process::Command::new(exe)
        .args(["--no-pager", "--color=never", "status"])
        .current_dir(&repo)
        .output()
        .expect("jj status");
    assert!(status_out.status.success());

    // Confirm Git HEAD is truly unborn.
    let head_check = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .current_dir(&repo)
        .output()
        .expect("git rev-parse");
    assert!(!head_check.status.success(), "expected unborn git HEAD");

    let backend = JjBackend;
    let mut pool = WorktreePool::new(&backend, &repo, &pool_dir).unwrap();
    let slots = pool.ensure(2, "HEAD").unwrap();
    assert_eq!(slots.len(), 2);
    assert!(slots[0].join("transient_docs/plan.md").exists());
    assert!(slots[1].join("transient_docs/plan.md").exists());

    // Missing explicit branch name must still error.
    assert!(pool.ensure(1, "nonexistent-branch").is_err());

    pool.prepare(1, "warmstart/t1738", "HEAD").unwrap();
    pool.prepare(2, "warmstart/t1739", "HEAD").unwrap();
    assert_eq!(
        fs::read_to_string(slots[0].join("transient_docs/plan.md")).unwrap(),
        "# Overlay FS Plan\n"
    );
    assert_eq!(
        fs::read_to_string(slots[1].join("transient_docs/plan.md")).unwrap(),
        "# Overlay FS Plan\n"
    );

    fs::write(slots[0].join("notes.md"), "seat 1 note\n").unwrap();
    let rescued = pool.park(1, "HEAD").unwrap();
    assert!(matches!(
        rescued,
        Some(Rescue::Commit {
            branch: Some(_),
            files: 1,
            ..
        })
    ));
    assert!(backend.current_branch(&slots[0]).unwrap().is_none());

    // Re-preparing seat 1's branch in slot 2 brings both the original plan and rescued note.
    pool.prepare(2, "warmstart/t1738", "HEAD").unwrap();
    assert_eq!(
        fs::read_to_string(slots[1].join("transient_docs/plan.md")).unwrap(),
        "# Overlay FS Plan\n"
    );
    assert_eq!(
        fs::read_to_string(slots[1].join("notes.md")).unwrap(),
        "seat 1 note\n"
    );

    let _ = fs::remove_dir_all(&sandbox);
}

#[test]
fn git_worktree_pool_errors_on_unborn_head() {
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    let serial = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
    let sandbox = warmstart_os::canonical_path(temp.join(format!("wvcs-gu-{}-{serial}", std::process::id())));
    let repo = sandbox.join("repo");
    let pool_dir = sandbox.join("repo_workspaces");
    fs::create_dir_all(&repo).unwrap();
    git_text(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("plan.md"), "# Plan\n").unwrap();

    let mut pool = WorktreePool::new(&GitBackend, &repo, &pool_dir).unwrap();
    let err = pool.ensure(1, "HEAD").unwrap_err();
    assert!(
        err.to_string().contains("HEAD does not resolve to a commit"),
        "unexpected error: {err}"
    );
    assert!(!pool_dir.exists());
    assert_eq!(fs::read_to_string(repo.join("plan.md")).unwrap(), "# Plan\n");

    let _ = fs::remove_dir_all(&sandbox);
}

#[test]
fn skips_unregistered_non_empty_slot_without_deleting_it_and_allocates_next_slots() {
    let fixture = Fixture::new();
    let orphan = fixture.pool.join("ws1");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("leftover.txt"), "keep me\n").unwrap();

    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    let slots = pool.ensure(2, "main").unwrap();
    assert_eq!(slots.len(), 2);
    assert_eq!(WorktreePool::slot_index(&slots[0]), Some(2));
    assert_eq!(WorktreePool::slot_index(&slots[1]), Some(3));
    assert_eq!(
        fs::read_to_string(orphan.join("leftover.txt")).unwrap(),
        "keep me\n"
    );

    pool.prepare(2, "warmstart/t1743-a", "main").unwrap();
    fs::write(slots[0].join("kept.txt"), "from ws2\n").unwrap();
    assert!(matches!(
        pool.park(2, "main").unwrap(),
        Some(Rescue::Commit {
            branch: Some(_),
            files: 1,
            ..
        })
    ));
    pool.prepare(3, "warmstart/t1743-a", "main").unwrap();
    assert_eq!(
        fs::read_to_string(slots[1].join("kept.txt")).unwrap(),
        "from ws2\n"
    );
}

#[test]
fn recovers_empty_unregistered_slot_directory() {
    let fixture = Fixture::new();
    let empty_slot = fixture.pool.join("ws1");
    fs::create_dir_all(&empty_slot).unwrap();

    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    let slots = pool.ensure(1, "main").unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(WorktreePool::slot_index(&slots[0]), Some(1));
    assert!(GitBackend.is_valid_workspace(&slots[0]));
    pool.prepare(1, "warmstart/t1743-empty", "main").unwrap();
}

#[test]
fn skips_corrupted_registered_git_worktree_missing_git_pointer() {
    let fixture = Fixture::new();
    let mut pool = WorktreePool::new(&GitBackend, &fixture.repo, &fixture.pool).unwrap();
    let initial = pool.ensure(1, "main").unwrap();
    let ws1 = &initial[0];
    assert!(ws1.join(".git").exists());

    // Simulate a half-removed worktree where `.git` was deleted while admin metadata remains.
    fs::remove_file(ws1.join(".git")).unwrap();
    fs::write(ws1.join("sentinel.txt"), "do not delete\n").unwrap();
    assert!(!GitBackend.is_valid_workspace(ws1));

    let slots = pool.ensure(1, "main").unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(WorktreePool::slot_index(&slots[0]), Some(2));
    assert_eq!(
        fs::read_to_string(ws1.join("sentinel.txt")).unwrap(),
        "do not delete\n"
    );
    pool.prepare(2, "warmstart/t1743-corrupt", "main").unwrap();
}

#[test]
fn jj_skips_unregistered_slot_and_recovers_deleted_slot_registration() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }
    let fixture = Fixture::new();
    let backend = JjBackend;
    backend.init_colocated(&fixture.repo, "main").unwrap();

    // 1. Delete an existing registered jj slot directory and ensure ensure() forgets stale state.
    let mut pool = WorktreePool::new(&backend, &fixture.repo, &fixture.pool).unwrap();
    let slots = pool.ensure(1, "main").unwrap();
    assert_eq!(WorktreePool::slot_index(&slots[0]), Some(1));
    fs::remove_dir_all(&slots[0]).unwrap();
    let recovered = pool.ensure(1, "main").unwrap();
    assert_eq!(WorktreePool::slot_index(&recovered[0]), Some(1));
    assert!(backend.is_valid_workspace(&recovered[0]));

    // 2. Replace ws2 with a non-empty unregistered directory and ensure ensure() skips it safely.
    let orphan = fixture.pool.join("ws2");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("orphan.txt"), "untouched\n").unwrap();
    let expanded = pool.ensure(2, "main").unwrap();
    assert_eq!(expanded.len(), 2);
    assert_eq!(WorktreePool::slot_index(&expanded[0]), Some(1));
    assert_eq!(WorktreePool::slot_index(&expanded[1]), Some(3));
    assert_eq!(
        fs::read_to_string(orphan.join("orphan.txt")).unwrap(),
        "untouched\n"
    );
}

#[test]
fn jj_recovers_stale_pooled_slot_on_prepare_and_park() {
    let exe = if cfg!(windows) { "jj.exe" } else { "jj" };
    if warmstart_os::which(exe).is_none() {
        eprintln!("skipping live jj test: jj 0.46+ is required");
        return;
    }

    let fixture = Fixture::new();
    let backend = JjBackend;
    backend.init_colocated(&fixture.repo, "main").unwrap();

    let mut pool = WorktreePool::new(&backend, &fixture.repo, &fixture.pool).unwrap();
    let slots = pool.ensure(2, "main").unwrap();
    let ws1 = &slots[0];
    let ws2 = &slots[1];

    // 1. Clean stale slot (rewritten bookmark via git update-ref + jj git import, matching t1779).
    let b1 = "warmstart/t1779-clean";
    pool.prepare(1, b1, "main").unwrap();
    fs::write(ws1.join("feat1.txt"), "from ws1\n").unwrap();
    jj_text(ws1, &["describe", "-m", "feat1"]);

    let orig_sha = git_text(&fixture.repo, &["rev-parse", b1]);
    let tree_sha = git_text(&fixture.repo, &["show", "-s", "--format=%T", &orig_sha]);
    let main_sha = git_text(&fixture.repo, &["rev-parse", "main"]);
    let rewritten_sha = git_text(
        &fixture.repo,
        &[
            "commit-tree",
            &tree_sha,
            "-p",
            &main_sha,
            "-m",
            "rebased feat1",
        ],
    );
    git_text(
        &fixture.repo,
        &["update-ref", &format!("refs/heads/{b1}"), &rewritten_sha],
    );
    jj_text(&fixture.repo, &["git", "import"]);

    // Confirm ws1 really is stale before prepare().
    let stale_out = Command::new(exe)
        .current_dir(ws1)
        .args(["--no-pager", "--color=never", "log", "--no-graph", "-r", "@"])
        .output()
        .unwrap();
    assert!(!stale_out.status.success());
    let stale_stderr = String::from_utf8_lossy(&stale_out.stderr);
    assert!(
        stale_stderr.contains("The working copy is stale"),
        "expected stale ws1, got: {stale_stderr}"
    );

    // prepare() must auto-recover the stale slot and switch cleanly to the next task branch.
    pool.prepare(1, "warmstart/t1779-next", "main").unwrap();
    assert_eq!(
        backend.current_branch(ws1).unwrap().as_deref(),
        Some("warmstart/t1779-next")
    );

    // 2. Dirty stale slot on park(): uncommitted edit must be preserved in jj history, not lost.
    let b2 = "warmstart/t1779-dirty";
    pool.prepare(2, b2, "main").unwrap();
    fs::write(ws2.join("feat2.txt"), "from ws2\n").unwrap();
    jj_text(ws2, &["describe", "-m", "feat2"]);
    let ws2_rev = jj_text(ws2, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    // Rewrite ws2's commit from trunk using pure jj so ws2 becomes stale.
    fs::write(fixture.repo.join("trunk-note.txt"), "trunk\n").unwrap();
    jj_text(&fixture.repo, &["describe", "-m", "trunk advance"]);
    jj_text(&fixture.repo, &["rebase", "-r", &ws2_rev, "-d", "@"]);
    // Write a dirty file after ws2 became stale.
    fs::write(ws2.join("late-dirty.txt"), "must survive\n").unwrap();

    pool.park(2, "main").unwrap();
    assert!(backend.current_branch(ws2).unwrap().is_none());
    let all_files = jj_text(
        &fixture.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-T",
            r#"diff.files().map(|f| f.path()).join(",") ++ "\n""#,
        ],
    );
    assert!(
        all_files.contains("late-dirty.txt"),
        "dirty file in stale jj slot must be preserved in jj history, got:\n{all_files}"
    );
}

#[test]
fn recent_branch_commits_reports_unlanded_commits_newest_first_with_limit() {
    let fixture = Fixture::new();
    let backend = GitBackend;

    // At main, there are no unlanded commits.
    assert!(recent_branch_commits(&fixture.repo, Some("main"), 5)
        .unwrap()
        .is_empty());
    assert!(recent_branch_commits(&fixture.repo, None, 5)
        .unwrap()
        .is_empty());

    // Create a task branch with three unlanded commits.
    backend
        .switch_branch(&fixture.repo, "warmstart/t1768-demo", Some("main"))
        .unwrap();
    for i in 1..=3 {
        fs::write(fixture.repo.join(format!("f{i}.txt")), format!("v{i}\n")).unwrap();
        commit(&fixture.repo, &format!("feat: step {i}"));
    }

    let all = recent_branch_commits(&fixture.repo, Some("main"), 5).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        all.iter().map(|c| c.subject.as_str()).collect::<Vec<_>>(),
        vec!["feat: step 3", "feat: step 2", "feat: step 1"]
    );
    assert!(all.iter().all(|c| !c.short_sha.is_empty()));

    let limited = recent_branch_commits(&fixture.repo, Some("main"), 2).unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].subject, "feat: step 3");
    assert_eq!(limited[1].subject, "feat: step 2");

    assert!(recent_branch_commits(&fixture.repo, Some("main"), 0)
        .unwrap()
        .is_empty());
}
