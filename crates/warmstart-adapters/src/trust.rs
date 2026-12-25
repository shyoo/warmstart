//! Workspace-trust dialog detection.
//!
//! ⛔ **The one narrow reading of a rendered screen this crate does, and it may produce exactly one
//! answer: "a trust dialog is in the way — do not type."** It never becomes state, never answers the
//! dialog, and never decides anything about a run. Every CLI here opens a folder-trust question in a
//! directory it has not seen, per account, and **swallows every keystroke until it is answered** —
//! measured 2026-08-27 on Claude Code (the usage probe typed `/usage` into it and its Enter accepted
//! the folder) and again the same day on Antigravity. The answer is to pre-trust the scratch dir and,
//! failing that, to notice the dialog and stop rather than type into it.
//!
//! ⚠️ Which words mark the dialog is each adapter's declaration
//! ([`crate::spec::AdapterInfo::trust_prompt_markers`]); this module never branches on an adapter id.

use crate::spec::AdapterInfo;

/// A trust dialog was found on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustPrompt {
    /// The marker that matched, as declared.
    pub marker: String,
}

/// Lower-case, ANSI-free, whitespace-collapsed text: dialogs are painted with cursor addressing and
/// arrive with no reliable line breaks.
///
/// ⚠️ Cursor-movement sequences become a space before the rest of the escapes are stripped:
/// `trust\x1b[3;5Hthe` is two words on screen, and stripping alone would weld them together.
pub fn normalise_screen(screen: &str) -> String {
    static MOVES: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let moves = MOVES.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[HfABCDEFGd]").expect("valid regex"));
    let spaced = moves.replace_all(screen, " ");
    let stripped = warmstart_pty::strip_ansi_str(&spaced);
    stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Find the first declared marker in `screen`.
pub fn detect_trust_prompt<S: AsRef<str>>(screen: &str, markers: &[S]) -> Option<TrustPrompt> {
    let text = normalise_screen(screen);
    markers
        .iter()
        .map(AsRef::as_ref)
        .find(|m| {
            let needle = m.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            !needle.is_empty() && text.contains(&needle)
        })
        .map(|m| TrustPrompt { marker: m.to_string() })
}

/// [`detect_trust_prompt`] with an adapter's own declared markers.
pub fn detect_for(info: &AdapterInfo, screen: &str) -> Option<TrustPrompt> {
    detect_trust_prompt(screen, &info.trust_prompt_markers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_markers_through_ansi_and_cursor_painting() {
        let screen = "\x1b[2J\x1b[1;1H\x1b[1mDo you trust\x1b[0m\x1b[3;5Hthe files in this folder?\x1b[5;1H> 1. Yes, proceed";
        let hit = detect_trust_prompt(screen, &["Do you trust the files in this folder?"]).unwrap();
        assert_eq!(hit.marker, "Do you trust the files in this folder?");
    }

    #[test]
    fn ignores_ordinary_screens_and_empty_markers() {
        assert!(detect_trust_prompt("Weekly Limit Remaining 94.52%", &["do you trust"]).is_none());
        assert!(detect_trust_prompt("anything", &[""]).is_none());
        let none: [&str; 0] = [];
        assert!(detect_trust_prompt("Do you trust this workspace?", &none).is_none());
    }
}
