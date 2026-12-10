//! Wire-level client identity sanitization (`PROTOCOL.md`, `HELLO.client`).
//!
//! `g3d-termd` is the single authority for terminal client-name sanitization;
//! keeping the predicate and clip logic in `g3d-wire` lets `g3d-termd` and
//! downstream clients (e.g. `agent-termd`) share one exact rule without drift.

/// Maximum UTF-8 byte length of a sanitized `HELLO.client` / owner / writer
/// client name (`PROTOCOL.md` 1.9).
pub const MAX_CLIENT_BYTES: usize = 128;

/// Characters disallowed in `HELLO.client` and terminal owner/writer labels:
/// all Unicode control characters plus invisible, zero-width, bidi-reordering,
/// line/paragraph separator, and tag format characters that could forge or
/// disguise displayed text.
pub fn is_disallowed_client_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0x00AD
                | 0x034F
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x2028..=0x202E
                | 0x2060..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0000..=0xE007F
        )
}

/// Reports whether [`sanitize_client`] would modify `raw` (either because it
/// exceeds [`MAX_CLIENT_BYTES`] or contains a disallowed character).
pub fn needs_client_sanitize(raw: &str) -> bool {
    raw.len() > MAX_CLIENT_BYTES || raw.chars().any(is_disallowed_client_char)
}

/// Strips [`is_disallowed_client_char`] characters and clips `raw` to at most
/// [`MAX_CLIENT_BYTES`] UTF-8 bytes on a character boundary.
pub fn sanitize_client(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_CLIENT_BYTES));
    for c in raw.chars() {
        if is_disallowed_client_char(c) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_CLIENT_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_controls_bidi_format_and_cgj() {
        let raw = "wall\x00\x1b[31m\x7f\u{0085}\u{00AD}\u{034F}\u{200B}\u{202E}\u{2066}\u{FEFF}\u{E0041}/m2";
        assert_eq!(sanitize_client(raw), "wall[31m/m2");
        assert!(is_disallowed_client_char('\u{034F}'));
        assert!(is_disallowed_client_char('\u{202E}'));
        assert!(is_disallowed_client_char('\u{E0001}'));
        assert!(!is_disallowed_client_char(' '));
        assert!(!is_disallowed_client_char('é'));
    }

    #[test]
    fn clips_at_utf8_char_boundary() {
        // 42 * 3 = 126 bytes; the 43rd 3-byte char would reach 129 > 128 and must not be split.
        let raw = "漢".repeat(50);
        let clean = sanitize_client(&raw);
        assert_eq!(clean.len(), 126);
        assert_eq!(clean.chars().count(), 42);
    }

    #[test]
    fn clean_ascii_under_cap_is_unchanged() {
        assert_eq!(sanitize_client("wall/host-1"), "wall/host-1");
        let exact = "a".repeat(MAX_CLIENT_BYTES);
        assert_eq!(sanitize_client(&exact), exact);
        let over = "a".repeat(MAX_CLIENT_BYTES + 10);
        assert_eq!(sanitize_client(&over).len(), MAX_CLIENT_BYTES);
    }

    #[test]
    fn needs_client_sanitize_detects_over_cap_and_disallowed_chars() {
        let exact = "a".repeat(MAX_CLIENT_BYTES);
        let over_one = "a".repeat(MAX_CLIENT_BYTES + 1);
        for clean in ["", "wall/host-1", "client-é", exact.as_str()] {
            assert!(!needs_client_sanitize(clean), "expected clean: {clean:?}");
            assert_eq!(sanitize_client(clean), clean);
        }
        for dirty in [over_one.as_str(), "ab\u{034F}cd", "a\x1bb", "a\x00b", "a\u{202E}b", "a\u{E0001}b"] {
            assert!(needs_client_sanitize(dirty), "expected dirty: {dirty:?}");
            assert_ne!(sanitize_client(dirty), dirty);
        }
    }
}
