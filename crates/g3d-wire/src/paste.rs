//! UTF-8 safe chunking for streamed `paste` requests (`PROTOCOL.md` "`paste`", feature
//! `paste_stream`).

use std::iter::FusedIterator;

/// Default upper bound (1 MiB) on a single streamed `paste` text chunk.
pub const PASTE_CHUNK_MAX: usize = 1 << 20;

/// Safe UTF-8 byte budget for one `paste` chunk given a daemon's `max_frame` and caller `cap`.
///
/// A JSON-escaped control byte expands up to 6 bytes (`\u0003`), and 1 KiB is reserved for the
/// surrounding JSON request envelope. The result is clamped to at least 4 bytes (enough for any
/// single Unicode scalar) and at most `cap.max(4)`.
pub fn chunk_budget(max_frame: usize, cap: usize) -> usize {
    let cap = cap.max(4);
    let from_frame = max_frame.saturating_sub(1024) / 6;
    from_frame.clamp(4, cap)
}

/// Iterator over valid UTF-8 chunks of a string, each at most `max_bytes` bytes (or a single
/// Unicode scalar when `max_bytes` is smaller than that scalar's UTF-8 length, so iteration
/// always makes progress and never panics).
///
/// An empty input yields zero chunks.
#[derive(Clone, Debug)]
pub struct ChunkIter<'a> {
    rest: &'a str,
    max_bytes: usize,
}

impl<'a> ChunkIter<'a> {
    /// Returns the remaining unyielded tail (empty once the final chunk has been yielded).
    pub fn remaining(&self) -> &'a str {
        self.rest
    }

    /// Returns `true` while further chunks remain after the one most recently yielded.
    pub fn has_more(&self) -> bool {
        !self.rest.is_empty()
    }
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if self.rest.is_empty() {
            return None;
        }
        let limit = self.rest.len().min(self.max_bytes);
        let mut cut = self.rest.floor_char_boundary(limit);
        if cut == 0 {
            // `max_bytes` is smaller than the next scalar's UTF-8 width (including `max_bytes == 0`):
            // emit one full scalar so we never split UTF-8, panic, or spin forever.
            cut = self.rest.chars().next().map_or(self.rest.len(), char::len_utf8);
        }
        let (head, tail) = self.rest.split_at(cut);
        self.rest = tail;
        Some(head)
    }
}

impl FusedIterator for ChunkIter<'_> {}

/// Splits `text` into valid UTF-8 chunks of at most `max_bytes` bytes (or a single Unicode scalar
/// when `max_bytes` is smaller than that scalar's UTF-8 encoding).
pub fn chunk_iter(text: &str, max_bytes: usize) -> ChunkIter<'_> {
    ChunkIter { rest: text, max_bytes }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_string_yields_no_chunks() {
        let mut it = chunk_iter("", 16);
        assert!(!it.has_more());
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None);
        assert_eq!(chunk_iter("", 0).collect::<Vec<_>>(), Vec::<&str>::new());
    }

    #[test]
    fn ascii_splits_at_exact_max_bytes_and_tracks_has_more() {
        let mut it = chunk_iter("abcdefgh", 3);
        let mut seen = Vec::new();
        while let Some(piece) = it.next() {
            seen.push((piece, it.has_more()));
        }
        assert_eq!(seen, vec![("abc", true), ("def", true), ("gh", false)]);
        assert_eq!(it.remaining(), "");
        assert_eq!(it.next(), None);

        // Exact multiple of `max_bytes`.
        assert_eq!(chunk_iter("abcdef", 3).collect::<Vec<_>>(), vec!["abc", "def"]);
        // Shorter than `max_bytes`.
        assert_eq!(chunk_iter("hi", 64).collect::<Vec<_>>(), vec!["hi"]);
    }

    #[test]
    fn multibyte_cjk_and_emoji_never_split_codepoints() {
        // 2-byte ('é'), 3-byte ('漢'), 4-byte ('🦀') scalars.
        let s = "aé漢🦀b";
        for max_bytes in 1..=s.len() + 2 {
            let chunks: Vec<&str> = chunk_iter(s, max_bytes).collect();
            assert_eq!(chunks.concat(), s, "max_bytes={max_bytes}");
            for ch in &chunks {
                assert!(!ch.is_empty());
                if ch.chars().count() > 1 {
                    assert!(ch.len() <= max_bytes, "max_bytes={max_bytes}, chunk={ch:?}");
                }
            }
        }
        // Specific boundary checks:
        // "漢" is 3 bytes; max_bytes=4 fits 1 char (3 B), not 2 (6 B).
        assert_eq!(chunk_iter("漢字語", 4).collect::<Vec<_>>(), vec!["漢", "字", "語"]);
        // "🦀" is 4 bytes; max_bytes=5 fits 1 emoji (4 B), max_bytes=8 fits 2 (8 B).
        assert_eq!(chunk_iter("🦀🔥✨", 5).collect::<Vec<_>>(), vec!["🦀", "🔥", "✨"]);
        assert_eq!(chunk_iter("🦀🔥✨", 8).collect::<Vec<_>>(), vec!["🦀🔥", "✨"]);
    }

    #[test]
    fn max_bytes_smaller_than_char_len_makes_progress_without_panic() {
        // max_bytes == 0 yields one scalar per step.
        assert_eq!(chunk_iter("aé漢🦀", 0).collect::<Vec<_>>(), vec!["a", "é", "漢", "🦀"]);
        // max_bytes == 2 is smaller than 3-byte CJK and 4-byte emoji.
        assert_eq!(chunk_iter("漢🦀xy", 2).collect::<Vec<_>>(), vec!["漢", "🦀", "xy"]);
        // max_bytes == 3 is smaller than 4-byte emoji.
        assert_eq!(chunk_iter("a🦀b", 3).collect::<Vec<_>>(), vec!["a", "🦀", "b"]);
    }

    #[test]
    fn chunk_budget_respects_max_frame_cap_and_floor() {
        assert_eq!(chunk_budget(crate::frame::DEFAULT_MAX_FRAME, PASTE_CHUNK_MAX), PASTE_CHUNK_MAX);
        assert_eq!(chunk_budget(crate::frame::DEFAULT_MAX_FRAME, 100), 100);
        assert_eq!(chunk_budget(2048, PASTE_CHUNK_MAX), (2048 - 1024) / 6);
        assert_eq!(chunk_budget(0, PASTE_CHUNK_MAX), 4);
        assert_eq!(chunk_budget(1024, 1), 4);
    }
}
