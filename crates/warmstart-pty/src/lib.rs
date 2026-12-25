//! Cross-platform PTY / ConPTY wrapper and terminal query responder.

pub mod backscroll;
pub mod session;
pub mod termquery;

pub use backscroll::{BackscrollBuffer, DEFAULT_SCROLLBACK_BYTES};
pub use session::{
    scrub_env_iter, scrubbed_host_env, PtyConfig, PtyError, PtyEvent, PtyExitStatus, PtySession,
};
pub use termquery::{QueryConfig, TerminalAnswerer};

/// Strip ANSI/VT escape sequences from raw PTY output bytes using `strip-ansi-escapes`.
pub fn strip_ansi(bytes: &[u8]) -> String {
    let stripped = strip_ansi_escapes::strip(bytes);
    String::from_utf8_lossy(&stripped).into_owned()
}

/// Strip ANSI/VT escape sequences from a UTF-8 string.
pub fn strip_ansi_str(text: &str) -> String {
    strip_ansi(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_sgr_osc_and_csi_preserving_utf8() {
        let input = "\x1b]0;Window Title\x07\x1b[32mHello\x1b[0m \x1b[1;34m한국어 🦀\x1b[0m\x1b[2K";
        assert_eq!(strip_ansi(input.as_bytes()), "Hello 한국어 🦀");
        assert_eq!(strip_ansi_str(input), "Hello 한국어 🦀");
    }
}
