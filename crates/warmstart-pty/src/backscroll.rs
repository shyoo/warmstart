//! Bounded, UTF-8-safe backscroll ring buffer matching `SCROLLBACK_BYTES` in `src/daemon/sessions.ts`.

use std::collections::VecDeque;

/// Enough backscroll that reopening the window does not look like the session lost its history.
pub const DEFAULT_SCROLLBACK_BYTES: usize = 256 * 1024;

/// A bounded byte ring buffer that evicts oldest bytes when full and trims any leading UTF-8
/// continuation bytes after eviction so multi-byte characters are never split at the front edge.
#[derive(Debug, Clone)]
pub struct BackscrollBuffer {
    max_bytes: usize,
    buf: VecDeque<u8>,
}

impl Default for BackscrollBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_SCROLLBACK_BYTES)
    }
}

impl BackscrollBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buf: VecDeque::with_capacity(max_bytes.min(8192)),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Append a chunk of PTY output bytes, truncating from the front if total exceeds `max_bytes`.
    pub fn push(&mut self, chunk: &[u8]) {
        if self.max_bytes == 0 || chunk.is_empty() {
            return;
        }

        let mut truncated = false;
        if chunk.len() >= self.max_bytes {
            self.buf.clear();
            let start = chunk.len() - self.max_bytes;
            self.buf.extend(&chunk[start..]);
            truncated = start > 0;
        } else {
            let overflow = (self.buf.len() + chunk.len()).saturating_sub(self.max_bytes);
            if overflow > 0 {
                self.buf.drain(..overflow);
                truncated = true;
            }
            self.buf.extend(chunk);
        }

        if truncated {
            self.trim_leading_utf8_continuations();
        }
    }

    /// Drop leading UTF-8 continuation bytes (`10xxxxxx`) left orphaned by front truncation.
    fn trim_leading_utf8_continuations(&mut self) {
        while let Some(&b) = self.buf.front() {
            if (b & 0b1100_0000) == 0b1000_0000 {
                self.buf.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }

    pub fn snapshot_utf8_lossy(&self) -> String {
        String::from_utf8_lossy(&self.snapshot_bytes()).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_capacity_and_zero_capacity() {
        let mut zero = BackscrollBuffer::new(0);
        zero.push(b"hello");
        assert!(zero.is_empty());
        assert_eq!(zero.max_bytes(), 0);
        assert_eq!(zero.snapshot_bytes(), b"");

        let mut exact = BackscrollBuffer::new(5);
        exact.push(b"hello");
        assert_eq!(exact.len(), 5);
        assert_eq!(exact.snapshot_bytes(), b"hello");
        assert_eq!(exact.snapshot_utf8_lossy(), "hello");
    }

    #[test]
    fn overflow_truncates_oldest_bytes() {
        let mut buf = BackscrollBuffer::new(6);
        buf.push(b"abcd");
        buf.push(b"efgh");
        assert_eq!(buf.snapshot_utf8_lossy(), "cdefgh");
        buf.push(b"ij");
        assert_eq!(buf.snapshot_utf8_lossy(), "efghij");
    }

    #[test]
    fn single_chunk_larger_than_capacity_keeps_tail() {
        let mut buf = BackscrollBuffer::new(4);
        buf.push(b"0123456789");
        assert_eq!(buf.snapshot_utf8_lossy(), "6789");
    }

    #[test]
    fn truncation_never_splits_multibyte_utf8_at_front() {
        // 2-byte UTF-8: 'é' = [0xC3, 0xA9]
        let mut b2 = BackscrollBuffer::new(5);
        b2.push("aéé".as_bytes()); // 5 bytes
        assert_eq!(b2.snapshot_utf8_lossy(), "aéé");
        b2.push(b"z"); // drops 'a' -> valid "ééz"
        assert_eq!(b2.snapshot_utf8_lossy(), "ééz");
        b2.push(b"!"); // drops 0xC3, must trim orphaned 0xA9 -> "éz!"
        let s2 = b2.snapshot_utf8_lossy();
        assert_eq!(s2, "éz!");
        assert!(!s2.contains('\u{fffd}'));

        // 3-byte UTF-8 (Hangul): '한' (3 bytes), '글' (3 bytes)
        let mut b3 = BackscrollBuffer::new(5);
        b3.push("한글".as_bytes()); // 6 bytes, tail 5 bytes starts mid-'한'
        let s3 = b3.snapshot_utf8_lossy();
        assert_eq!(s3, "글");
        assert!(!s3.contains('\u{fffd}'));

        // 4-byte UTF-8 (emoji): '🦀' (4 bytes)
        let mut b4 = BackscrollBuffer::new(6);
        b4.push("🦀ab".as_bytes()); // 6 bytes
        b4.push(b"c"); // drops lead byte of 🦀, must drop remaining 3 continuation bytes -> "abc"
        let s4 = b4.snapshot_utf8_lossy();
        assert_eq!(s4, "abc");
        assert!(!s4.contains('\u{fffd}'));

        // Backscroll clears cleanly.
        b4.clear();
        assert!(b4.is_empty());
    }
}
