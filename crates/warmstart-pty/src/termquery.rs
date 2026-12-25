//! Answer a TUI's terminal queries on a PTY nobody is watching.
//!
//! Ported from `src/daemon/termquery.ts` (CPR `ESC[6n` -> `ESC[1;1R`) and extended with optional
//! responders for DA1 (`CSI c`), DA2 (`CSI > c`), OSC color queries (`10;?`, `11;?`, `12;?`), and
//! DECRQM mode queries (`CSI ? <mode> $ p`) so interactive CLIs never hang waiting for a terminal
//! reply on headless PTYs.
//!
//! This never parses ANSI to determine task/agent state — it only replies to explicit queries
//! addressed to the terminal with fixed stand-in answers.

/// Which terminal queries `TerminalAnswerer` should answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryConfig {
    /// DSR 6 cursor position request: `ESC[6n` -> `ESC[1;1R`, `ESC[?6n` -> `ESC[?1;1R`.
    pub cpr: bool,
    /// Primary Device Attributes: `ESC[c` / `ESC[0c` -> `ESC[?62;22c` (VT220 + ANSI color).
    pub da1: bool,
    /// Secondary Device Attributes: `ESC[>c` / `ESC[>0c` -> `ESC[>0;276;0c`.
    pub da2: bool,
    /// OSC 10/11/12 color queries: `ESC]10;?(BEL|ST)` etc. -> fixed dark-theme RGB reply.
    pub osc_colors: bool,
    /// DECRQM mode queries: `ESC[?<digits>$p` -> `ESC[?<digits>;0$y` (not recognized).
    pub decrqm: bool,
}

impl Default for QueryConfig {
    fn default() -> Self {
        Self::all()
    }
}

impl QueryConfig {
    /// Enable all supported query responders (CPR, DA1, DA2, OSC colors, DECRQM).
    pub const fn all() -> Self {
        Self {
            cpr: true,
            da1: true,
            da2: true,
            osc_colors: true,
            decrqm: true,
        }
    }

    /// Match `src/daemon/termquery.ts`: answer only `ESC[6n` with `ESC[1;1R`.
    pub const fn cpr_only() -> Self {
        Self {
            cpr: true,
            da1: false,
            da2: false,
            osc_colors: false,
            decrqm: false,
        }
    }
}

const MAX_CARRY_BYTES: usize = 32;

const CPR_REPLY: &[u8] = b"\x1b[1;1R";
const DEC_CPR_REPLY: &[u8] = b"\x1b[?1;1R";
const DA1_REPLY: &[u8] = b"\x1b[?62;22c";
const DA2_REPLY: &[u8] = b"\x1b[>0;276;0c";

/// One answerer per PTY session because queries can straddle chunk boundaries.
#[derive(Debug, Clone)]
pub struct TerminalAnswerer {
    config: QueryConfig,
    carry: Vec<u8>,
    answered: usize,
}

impl Default for TerminalAnswerer {
    fn default() -> Self {
        Self::new(QueryConfig::all())
    }
}

enum MatchStatus {
    /// Matched a query spanning `bytes[start..end]`; `reply` is appended if enabled.
    Matched { end: usize, reply: Option<Vec<u8>> },
    /// Prefix of a potentially valid query that needs more bytes.
    Incomplete,
    /// Not a recognized query starting at `start`.
    NoMatch,
}

impl TerminalAnswerer {
    pub fn new(config: QueryConfig) -> Self {
        Self {
            config,
            carry: Vec::new(),
            answered: 0,
        }
    }

    /// Match `src/daemon/termquery.ts` behavior exactly (`ESC[6n` only).
    pub fn cpr_only() -> Self {
        Self::new(QueryConfig::cpr_only())
    }

    pub fn config(&self) -> QueryConfig {
        self.config
    }

    pub fn answered(&self) -> usize {
        self.answered
    }

    /// Feed one chunk of raw PTY output bytes; returns reply bytes to write back, if any.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if chunk.is_empty() && self.carry.is_empty() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity(self.carry.len() + chunk.len());
        buf.extend_from_slice(&self.carry);
        buf.extend_from_slice(chunk);
        self.carry.clear();

        let mut reply = Vec::new();
        let mut i = 0usize;
        while i < buf.len() {
            if buf[i] != 0x1b {
                i += 1;
                continue;
            }
            if i + 1 >= buf.len() {
                self.save_carry(&buf[i..]);
                break;
            }
            match buf[i + 1] {
                b'[' => match self.match_csi(&buf, i) {
                    MatchStatus::Matched { end, reply: r } => {
                        if let Some(bytes) = r {
                            reply.extend_from_slice(&bytes);
                            self.answered += 1;
                        }
                        i = end;
                    }
                    MatchStatus::Incomplete => {
                        let rem = &buf[i..];
                        if rem.len() <= MAX_CARRY_BYTES {
                            self.save_carry(rem);
                            break;
                        }
                        // Unterminated or oversized sequence; move past ESC to avoid stalling.
                        i += 1;
                    }
                    MatchStatus::NoMatch => {
                        i += 1;
                    }
                },
                b']' => match self.match_osc(&buf, i) {
                    MatchStatus::Matched { end, reply: r } => {
                        if let Some(bytes) = r {
                            reply.extend_from_slice(&bytes);
                            self.answered += 1;
                        }
                        i = end;
                    }
                    MatchStatus::Incomplete => {
                        let rem = &buf[i..];
                        if rem.len() <= MAX_CARRY_BYTES {
                            self.save_carry(rem);
                            break;
                        }
                        i += 1;
                    }
                    MatchStatus::NoMatch => {
                        i += 1;
                    }
                },
                _ => {
                    i += 1;
                }
            }
        }
        reply
    }

    /// Convenience UTF-8 wrapper matching `terminalAnswerer().push(data)` in TypeScript.
    pub fn push_str(&mut self, chunk: &str) -> String {
        let out = self.push(chunk.as_bytes());
        String::from_utf8_lossy(&out).into_owned()
    }

    fn save_carry(&mut self, tail: &[u8]) {
        self.carry.clear();
        if tail.len() <= MAX_CARRY_BYTES {
            self.carry.extend_from_slice(tail);
        } else {
            self.carry
                .extend_from_slice(&tail[tail.len() - MAX_CARRY_BYTES..]);
        }
    }

    fn match_csi(&self, buf: &[u8], start: usize) -> MatchStatus {
        let body = &buf[start + 2..];
        if body.is_empty() {
            return MatchStatus::Incomplete;
        }

        // Only inspect candidate prefixes for CPR, DA1, DA2, and DECRQM.
        match body[0] {
            b'c' => MatchStatus::Matched {
                end: start + 3,
                reply: self.config.da1.then(|| DA1_REPLY.to_vec()),
            },
            b'0' => {
                if body.len() < 2 {
                    return MatchStatus::Incomplete;
                }
                if body[1] == b'c' {
                    MatchStatus::Matched {
                        end: start + 4,
                        reply: self.config.da1.then(|| DA1_REPLY.to_vec()),
                    }
                } else {
                    MatchStatus::NoMatch
                }
            }
            b'6' => {
                if body.len() < 2 {
                    return MatchStatus::Incomplete;
                }
                if body[1] == b'n' {
                    MatchStatus::Matched {
                        end: start + 4,
                        reply: self.config.cpr.then(|| CPR_REPLY.to_vec()),
                    }
                } else {
                    MatchStatus::NoMatch
                }
            }
            b'>' => {
                if body.len() < 2 {
                    return MatchStatus::Incomplete;
                }
                if body[1] == b'c' {
                    MatchStatus::Matched {
                        end: start + 4,
                        reply: self.config.da2.then(|| DA2_REPLY.to_vec()),
                    }
                } else if body[1] == b'0' {
                    if body.len() < 3 {
                        return MatchStatus::Incomplete;
                    }
                    if body[2] == b'c' {
                        MatchStatus::Matched {
                            end: start + 5,
                            reply: self.config.da2.then(|| DA2_REPLY.to_vec()),
                        }
                    } else {
                        MatchStatus::NoMatch
                    }
                } else {
                    MatchStatus::NoMatch
                }
            }
            b'?' => {
                if body.len() < 2 {
                    return MatchStatus::Incomplete;
                }
                // Check DEC CPR: ESC [ ? 6 n
                if body[1] == b'6' && body.len() == 2 {
                    return MatchStatus::Incomplete;
                }
                if body[1] == b'6' && body[2] == b'n' {
                    return MatchStatus::Matched {
                        end: start + 5,
                        reply: self.config.cpr.then(|| DEC_CPR_REPLY.to_vec()),
                    };
                }
                // Check DECRQM: ESC [ ? <digits> $ p
                let mut j = 1usize;
                while j < body.len() && body[j].is_ascii_digit() {
                    j += 1;
                }
                if j == 1 {
                    return MatchStatus::NoMatch;
                }
                if j >= body.len() {
                    return if j <= 10 {
                        MatchStatus::Incomplete
                    } else {
                        MatchStatus::NoMatch
                    };
                }
                if body[j] == b'$' {
                    if j + 1 >= body.len() {
                        return MatchStatus::Incomplete;
                    }
                    if body[j + 1] == b'p' {
                        let digits = &body[1..j];
                        let reply = self.config.decrqm.then(|| {
                            let mut r = Vec::with_capacity(digits.len() + 8);
                            r.extend_from_slice(b"\x1b[?");
                            r.extend_from_slice(digits);
                            r.extend_from_slice(b";0$y");
                            r
                        });
                        return MatchStatus::Matched {
                            end: start + 2 + j + 2,
                            reply,
                        };
                    }
                }
                MatchStatus::NoMatch
            }
            _ => MatchStatus::NoMatch,
        }
    }

    fn match_osc(&self, buf: &[u8], start: usize) -> MatchStatus {
        let body = &buf[start + 2..];
        if body.is_empty() {
            return MatchStatus::Incomplete;
        }
        // OSC color queries are strictly `ESC ] (10|11|12) ; ? (BEL | ST)`.
        let code_prefix: &[u8] = if body.len() == 1 {
            return if body[0] == b'1' {
                MatchStatus::Incomplete
            } else {
                MatchStatus::NoMatch
            };
        } else if body.starts_with(b"10") {
            b"10"
        } else if body.starts_with(b"11") {
            b"11"
        } else if body.starts_with(b"12") {
            b"12"
        } else {
            return MatchStatus::NoMatch;
        };

        let after_code = &body[2..];
        if after_code.is_empty() {
            return MatchStatus::Incomplete;
        }
        if after_code[0] != b';' {
            return MatchStatus::NoMatch;
        }
        if after_code.len() < 2 {
            return MatchStatus::Incomplete;
        }
        if after_code[1] != b'?' {
            return MatchStatus::NoMatch;
        }
        if after_code.len() < 3 {
            return MatchStatus::Incomplete;
        }

        let (end, term): (usize, &[u8]) = if after_code[2] == 0x07 {
            (start + 2 + 2 + 3, b"\x07")
        } else if after_code[2] == 0x1b {
            if after_code.len() < 4 {
                return MatchStatus::Incomplete;
            }
            if after_code[3] == b'\\' {
                (start + 2 + 2 + 4, b"\x1b\\")
            } else {
                return MatchStatus::NoMatch;
            }
        } else {
            return MatchStatus::NoMatch;
        };

        let rgb: &[u8] = match code_prefix {
            b"11" => b"rgb:1e1e/1e1e/1e1e",
            _ => b"rgb:e5e5/e5e5/e5e5",
        };
        let reply = self.config.osc_colors.then(|| {
            let mut r = Vec::with_capacity(2 + 2 + 1 + rgb.len() + term.len());
            r.extend_from_slice(b"\x1b]");
            r.extend_from_slice(code_prefix);
            r.push(b';');
            r.extend_from_slice(rgb);
            r.extend_from_slice(term);
            r
        });
        MatchStatus::Matched { end, reply }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpr_only_matches_typescript_behavior() {
        let mut answer = TerminalAnswerer::cpr_only();
        assert_eq!(answer.push_str("\x1b[6n"), "\x1b[1;1R");
        assert_eq!(answer.answered(), 1);

        // Measured 2026-09-13: Muse Code 1.2.1 startup sequence before its first CPR.
        let startup = "\x1b]10;?\x07\x1b]11;?\x07\x1b[?2004h\x1b[?1004h\x1b[0 q\x1b[?25l\x1b[>3u\x1b[?u\x1b[c";
        assert_eq!(answer.push_str(startup), "");
        assert_eq!(answer.push_str("\x1b[6n text \x1b[6n"), "\x1b[1;1R\x1b[1;1R");
        assert_eq!(answer.answered(), 3);
    }

    #[test]
    fn answers_all_supported_queries() {
        let mut answer = TerminalAnswerer::default();
        assert_eq!(answer.push_str("\x1b[6n"), "\x1b[1;1R");
        assert_eq!(answer.push_str("\x1b[?6n"), "\x1b[?1;1R");
        assert_eq!(answer.push_str("\x1b[c"), "\x1b[?62;22c");
        assert_eq!(answer.push_str("\x1b[0c"), "\x1b[?62;22c");
        assert_eq!(answer.push_str("\x1b[>c"), "\x1b[>0;276;0c");
        assert_eq!(answer.push_str("\x1b[>0c"), "\x1b[>0;276;0c");
        assert_eq!(
            answer.push_str("\x1b]10;?\x07"),
            "\x1b]10;rgb:e5e5/e5e5/e5e5\x07"
        );
        assert_eq!(
            answer.push_str("\x1b]11;?\x1b\\"),
            "\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"
        );
        assert_eq!(
            answer.push_str("\x1b]12;?\x07"),
            "\x1b]12;rgb:e5e5/e5e5/e5e5\x07"
        );
        assert_eq!(answer.push_str("\x1b[?2004$p"), "\x1b[?2004;0$y");
        assert_eq!(answer.answered(), 10);
    }

    #[test]
    fn handles_queries_split_across_chunks() {
        let mut answer = TerminalAnswerer::default();
        assert_eq!(answer.push_str("drawn \x1b[6"), "");
        assert_eq!(answer.push_str("n more"), "\x1b[1;1R");
        assert_eq!(answer.push_str("n"), "");

        // Split DA2
        assert_eq!(answer.push_str("\x1b[>"), "");
        assert_eq!(answer.push_str("0c"), "\x1b[>0;276;0c");

        // Split OSC with ST terminator
        assert_eq!(answer.push_str("\x1b]11;?\x1b"), "");
        assert_eq!(answer.push_str("\\"), "\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\");

        // Split DECRQM
        assert_eq!(answer.push_str("\x1b[?1004$"), "");
        assert_eq!(answer.push_str("p"), "\x1b[?1004;0$y");

        // Byte-by-byte CPR
        let mut out = Vec::new();
        for b in b"\x1b[6n" {
            out.extend_from_slice(&answer.push(&[*b]));
        }
        assert_eq!(out, b"\x1b[1;1R");
        assert_eq!(answer.answered(), 5);
    }

    #[test]
    fn ignores_reports_cursor_moves_and_mode_sets() {
        let mut answer = TerminalAnswerer::default();
        let non_queries = "\x1b[1;1R\x1b[6;1H\x1b[?2004h\x1b[?1004l\x1b]0;title\x07\x1b]10;rgb:1111/2222/3333\x07";
        assert_eq!(answer.push_str(non_queries), "");
        assert_eq!(answer.answered(), 0);
    }

    #[test]
    fn bounds_carry_on_incomplete_or_oversized_sequences() {
        let mut answer = TerminalAnswerer::default();
        // Oversized unterminated CSI ? digits never panics or blocks later queries.
        let junk = format!("\x1b[?{}", "9".repeat(64));
        assert_eq!(answer.push_str(&junk), "");
        assert_eq!(answer.push_str("\x1b[6n"), "\x1b[1;1R");
        assert_eq!(answer.answered(), 1);
    }
}
