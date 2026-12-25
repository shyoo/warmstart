use std::path::Path;

use crate::command::{run, text_line};
use crate::git::{branch_ref, git, require_revision};
use crate::{Result, VcsError, RESCUE_TRAILER};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginAction {
    Push,
    PullRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Updated { commit: String },
    UpToDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoTrust {
    Own,
    External,
    Unknown,
}

impl RepoTrust {
    /// Classify the authenticated viewer's GitHub permission. A collaborator with WRITE
    /// permission can push but does not maintain the repository.
    pub fn from_viewer_permission(permission: Option<&str>) -> Self {
        match permission
            .map(|value| value.trim().to_ascii_uppercase())
            .as_deref()
        {
            Some("ADMIN" | "MAINTAIN") => Self::Own,
            Some("WRITE" | "TRIAGE" | "READ") => Self::External,
            _ => Self::Unknown,
        }
    }
}

/// The calling application constructs this from an explicit operator confirmation for
/// the current operation. The destination and action must both match.
pub struct OriginApproval<'a> {
    pub url: &'a str,
    pub action: OriginAction,
}

fn origin_url(cwd: &Path, action: OriginAction) -> Result<Option<String>> {
    // Use the effective destination. A pushurl or URL rewrite can point to a different
    // repository from the fetch URL in the project settings.
    let mut args = vec!["remote", "get-url", "--all"];
    if action == OriginAction::Push {
        args.push("--push");
    }
    args.push("origin");
    let Some(output) = run("git", cwd, &args, Some(2))? else {
        return Ok(None);
    };
    let url = text_line(output)?;
    if url.is_empty() || url.contains(['\r', '\n']) {
        return Err(VcsError::Message(
            "origin must resolve to one destination".into(),
        ));
    }
    Ok(Some(url))
}

fn refusal(
    url: &str,
    action: OriginAction,
    trust_for_url: impl FnOnce(&str) -> RepoTrust,
    approval: Option<&OriginApproval<'_>>,
) -> Option<String> {
    if approval.is_some_and(|approval| approval.action == action && approval.url == url) {
        return None;
    }
    let reason = match trust_for_url(url) {
        RepoTrust::Own => return None,
        RepoTrust::External => "the operator does not maintain origin",
        RepoTrust::Unknown => "the operator's permission on origin is unknown",
    };
    let operation = match action {
        OriginAction::Push => "pushing",
        OriginAction::PullRequest => "opening a pull request",
    };
    Some(format!(
        "{reason}. Explicit confirmation is required before {operation}."
    ))
}

/// Check automatic delivery to origin using a permission reading for the effective URL.
/// The caller supplies evidence from its repository trust service.
pub fn origin_refusal(
    cwd: &Path,
    action: OriginAction,
    trust_for_url: impl FnOnce(&str) -> RepoTrust,
    approval: Option<&OriginApproval<'_>>,
) -> Result<Option<String>> {
    Ok(origin_url(cwd, action)?.and_then(|url| refusal(&url, action, trust_for_url, approval)))
}

/// Return the authorized URL for an outward action. For a pull request, use this URL
/// to select the base repository. The caller separately checks any push used to publish its head.
pub fn guard_origin(
    cwd: &Path,
    action: OriginAction,
    trust_for_url: impl FnOnce(&str) -> RepoTrust,
    approval: Option<&OriginApproval<'_>>,
) -> Result<String> {
    let url = origin_url(cwd, action)?
        .ok_or_else(|| VcsError::Message("origin is not configured".into()))?;
    if let Some(reason) = refusal(&url, action, trust_for_url, approval) {
        return Err(VcsError::Message(reason));
    }
    Ok(url)
}

/// Push the selected Git branch or colocated jj bookmark through the origin guard.
pub fn push_to_target(
    cwd: &Path,
    branch: &str,
    target: &str,
    trust_for_url: impl FnOnce(&str) -> RepoTrust,
    approval: Option<&OriginApproval<'_>>,
) -> Result<PushOutcome> {
    let src = require_revision(cwd, &branch_ref(cwd, branch)?)?;
    let dst = branch_ref(cwd, target)?;
    let message =
        String::from_utf8_lossy(&git(cwd, &["show", "-s", "--format=%B", &src])?).into_owned();
    if message.lines().any(|line| {
        line.strip_prefix(RESCUE_TRAILER)
            .is_some_and(|suffix| suffix.starts_with(": "))
    }) {
        return Err(VcsError::Message(
            "amend or build on the rescue commit before pushing".into(),
        ));
    }
    let url = guard_origin(cwd, OriginAction::Push, trust_for_url, approval)?;
    if origin_url(cwd, OriginAction::Push)?.as_deref() != Some(url.as_str()) {
        return Err(VcsError::Message(
            "origin changed during the permission check".into(),
        ));
    }
    let output = text_line(git(
        cwd,
        &[
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            "origin",
            &format!("{src}:{dst}"),
        ],
    )?)?;
    for line in output.lines() {
        let mut fields = line.split('\t');
        let Some(flag) = fields.next() else { continue };
        let Some((_, destination)) = fields.next().and_then(|refs| refs.rsplit_once(':')) else {
            continue;
        };
        if destination == dst {
            match flag {
                "=" => return Ok(PushOutcome::UpToDate),
                " " | "*" => return Ok(PushOutcome::Updated { commit: src }),
                _ => break,
            }
        }
    }
    Err(VcsError::Message(
        "Git did not report whether it updated the target".into(),
    ))
}
