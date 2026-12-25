//! Codepoint width and grapheme-cluster break rules for monospace cells:
//! the terminal's cells and the code editor's columns.
//!
//! Ported from github.com/ghostty-org/ghostty (`src/unicode/`), MIT License,
//! Copyright (c) 2024 Mitchell Hashimoto, Ghostty contributors.
//!
//! Port of ghostty `src/unicode/` semantics (which uses generated uucode
//! tables): cell width clamped to `[0, 2]`, and UAX #29 extended grapheme
//! cluster boundary rules for mode 2027 grapheme clustering.
//!
//! LANE CONTRACT: implement with embedded static range tables (sorted
//! ranges + binary search is fine). Required behaviors:
//! - `char_width`: 0 for zero-width (Mn/Me combining, Cf format chars incl.
//!   ZWJ U+200D and ZWNJ, U+200B, Hangul jungseong/jongseong V/T jamo),
//!   2 for East Asian Wide + Fullwidth (incl. emoji presentation range
//!   U+1F300.. blocks, CJK, Hangul syllables), 1 otherwise. Control chars
//!   never reach this (stream handles C0/C1). Soft hyphen U+00AD is 1
//!   (matches ghostty/uucode).
//! - `grapheme_break(before, after, state)`: UAX #29 rules ported from
//!   ghostty `src/unicode/grapheme.zig` including GB9b/GB11 (extended
//!   pictographic ZWJ sequences, needs the state), GB12/13 (regional
//!   indicator pairs, needs the state), Hangul L/V/T composition.
//!   Port ghostty's grapheme break tests where feasible.
//!
//! ## Data
//!
//! The UCD 15.1.0 range tables and break state machine live in `glyph-unicode`
//! so `glyph-vt`, `glyph-font`, and `glyph-ui` share one source of truth.

pub use glyph_unicode::{GraphemeState, UNICODE_VERSION, char_width, grapheme_break_vt as grapheme_break};

#[cfg(test)]
mod tests {
    use super::*;

    fn joins(cp1: u32, cp2: u32) -> bool {
        let mut state = GraphemeState::default();
        !grapheme_break(cp1, cp2, &mut state)
    }

    /// Segment a codepoint run the way a printer with mode 2027 would:
    /// carry the break state along a cluster, reset it at each new one.
    fn clusters(cps: &[u32]) -> Vec<Vec<u32>> {
        let mut out: Vec<Vec<u32>> = Vec::new();
        let mut state = GraphemeState::default();
        for (i, &cp) in cps.iter().enumerate() {
            if i == 0 || grapheme_break(cps[i - 1], cp, &mut state) {
                state.reset();
                out.push(vec![cp]);
            } else {
                out.last_mut().unwrap().push(cp);
            }
        }
        out
    }

    /// Width of a whole cluster, the way ghostty's `graphemeWidth` adds up:
    /// the widest contributing codepoint wins, clamped to 2.
    fn cluster_widths(cps: &[u32]) -> Vec<u8> {
        clusters(cps).iter().map(|c| c.iter().map(|&cp| char_width(cp)).max().unwrap_or(0)).collect()
    }

    // Table sorted/merged and Hangul partition invariants are tested directly in `glyph-unicode`.

    // ------------------------------------------------------------- width

    #[test]
    fn width_narrow() {
        assert_eq!(char_width('a' as u32), 1);
        assert_eq!(char_width(' ' as u32), 1);
        assert_eq!(char_width('~' as u32), 1);
        assert_eq!(char_width(0x00A0), 1); // no-break space
        assert_eq!(char_width(0x00E9), 1); // é
        assert_eq!(char_width(0x2502), 1); // box drawing, East Asian ambiguous
        assert_eq!(char_width(0x1F1E6 - 1), 1); // just below the flag block
    }

    #[test]
    fn width_wide() {
        assert_eq!(char_width('漢' as u32), 2); // U+6F22, East Asian Wide
        assert_eq!(char_width(0xFF21), 2); // fullwidth A
        assert_eq!(char_width(0x3042), 2); // hiragana A
        assert_eq!(char_width(0xAC00), 2); // Hangul syllable GA
        assert_eq!(char_width(0x1F44D), 2); // 👍 emoji presentation
        assert_eq!(char_width(0x1F1E6), 2); // regional indicator A
        assert_eq!(char_width(0x231A), 2); // ⌚ emoji presentation
        assert_eq!(char_width(0x1F3FF), 2); // skin tone, standalone patch
        assert_eq!(char_width(0x4E00), 2); // CJK ideograph
    }

    #[test]
    fn width_zero() {
        assert_eq!(char_width(0), 0);
        assert_eq!(char_width(0x0301), 0); // combining acute
        assert_eq!(char_width(0x200D), 0); // ZWJ
        assert_eq!(char_width(0x200C), 0); // ZWNJ
        assert_eq!(char_width(0x200B), 0); // zero width space
        assert_eq!(char_width(0x2060), 0); // word joiner
        assert_eq!(char_width(0xFE0F), 0); // variation selector 16
        assert_eq!(char_width(0xFE0E), 0); // variation selector 15
        assert_eq!(char_width(0xFEFF), 0); // BOM / ZWNBSP
        assert_eq!(char_width(0x20E3), 0); // combining enclosing keycap (Me)
        assert_eq!(char_width(0x1160), 0); // Hangul jungseong filler (V)
        assert_eq!(char_width(0x11A8), 0); // Hangul jongseong kiyeok (T)
        assert_eq!(char_width(0xD7B0), 0); // Hangul Jamo Extended-B, V
        assert_eq!(char_width(0xE0100), 0); // variation selector 17
    }

    #[test]
    fn width_ghostty_exceptions() {
        // Soft hyphen is Cf but ghostty/uucode give it a cell.
        assert_eq!(char_width(0x00AD), 1);
        // Prepend codepoints keep their standalone width even though they
        // are Cf, so they do not vanish from the screen.
        assert_eq!(char_width(0x0600), 1); // Arabic number sign
        assert_eq!(char_width(0x110BD), 1); // Kaithi number sign
        // Emoji modifiers are Extend but paint as a colour patch alone.
        assert_eq!(char_width(0x1F3FB), 2);
    }

    #[test]
    fn width_is_always_clamped() {
        for cp in 0..0x11000u32 {
            assert!(char_width(cp) <= 2, "U+{cp:04X}");
        }
    }

    // ----------------------------------------------------- grapheme break

    #[test]
    fn break_plain_text() {
        assert!(!joins('a' as u32, 'b' as u32));
        assert!(!joins('漢' as u32, '字' as u32));
        assert_eq!(clusters(&['a' as u32, 'b' as u32]).len(), 2);
    }

    #[test]
    fn break_combining_marks() {
        // GB9: e + combining acute is one cluster.
        assert!(joins('e' as u32, 0x0301));
        assert_eq!(clusters(&['e' as u32, 0x0301]), vec![vec!['e' as u32, 0x0301]]);
        // Several marks in a row keep extending it.
        let cps = ['e' as u32, 0x0301, 0x0308, 'x' as u32];
        assert_eq!(clusters(&cps).len(), 2);
        assert_eq!(cluster_widths(&cps), vec![1, 1]);
        // GB9a: a spacing mark attaches to the base.
        assert!(joins(0x0915, 0x093E)); // ka + vowel sign aa
        // GB9b: a prepend attaches to what follows.
        assert!(joins(0x0600, 0x0661)); // Arabic number sign + digit one
    }

    #[test]
    fn break_hangul() {
        // GB6: L x V
        assert!(joins(0x1100, 0x1161));
        // GB6: L x L, L x LV, L x LVT
        assert!(joins(0x1100, 0x1100));
        assert!(joins(0x1100, 0xAC00));
        assert!(joins(0x1100, 0xAC01));
        // GB7: V x V, V x T, LV x V, LV x T
        assert!(joins(0x1161, 0x1161));
        assert!(joins(0x1161, 0x11A8));
        assert!(joins(0xAC00, 0x1161));
        assert!(joins(0xAC00, 0x11A8));
        // GB8: LVT x T, T x T
        assert!(joins(0xAC01, 0x11A8));
        assert!(joins(0x11A8, 0x11A8));
        // But not the other way around.
        assert!(!joins(0x1161, 0x1100)); // V then L
        assert!(!joins(0x11A8, 0x1161)); // T then V
        // A full syllable spelled in jamo is one cluster, one cell.
        let cps = [0x1100, 0x1161, 0x11A8];
        assert_eq!(clusters(&cps).len(), 1);
        assert_eq!(cluster_widths(&cps), vec![2]);
    }

    /// GB9c: a Devanagari conjunct is one cluster, so क्त does not fall
    /// apart into two cells. Cases taken from GraphemeBreakTest.txt.
    #[test]
    fn break_indic_conjuncts() {
        // ka + virama + ta
        assert_eq!(clusters(&[0x0915, 0x094D, 0x0924]).len(), 1);
        // a doubled virama still links
        assert_eq!(clusters(&[0x0915, 0x094D, 0x094D, 0x0924]).len(), 1);
        // a ZWJ between the linker and the consonant is InCB=Extend
        assert_eq!(clusters(&[0x0915, 0x094D, 0x200D, 0x0924]).len(), 1);
        // nukta (InCB=Extend) before the linker
        assert_eq!(clusters(&[0x0915, 0x093C, 0x094D, 0x0924]).len(), 1);
        // chains restart at every consonant
        assert_eq!(clusters(&[0x0915, 0x094D, 0x0924, 0x094D, 0x092F]).len(), 1);
        // without a linker the two consonants are separate clusters
        assert_eq!(clusters(&[0x0915, 0x0924]).len(), 2);
        // and a consonant that follows something else does not join
        assert_eq!(clusters(&['a' as u32, 0x094D, 0x0924]).len(), 2);
        // the whole conjunct occupies one cell
        assert_eq!(cluster_widths(&[0x0915, 0x094D, 0x0924]), vec![1]);
    }

    #[test]
    fn break_regional_indicators() {
        // Two regional indicators make a flag, a third starts a new one.
        let mut state = GraphemeState::default();
        assert!(!grapheme_break(0x1F1E6, 0x1F1E7, &mut state));
        assert!(grapheme_break(0x1F1E7, 0x1F1E8, &mut state));

        assert_eq!(clusters(&[0x1F1E6, 0x1F1E7]).len(), 1);
        assert_eq!(clusters(&[0x1F1E6, 0x1F1E7, 0x1F1E8]).len(), 2);
        assert_eq!(clusters(&[0x1F1E6, 0x1F1E7, 0x1F1E8, 0x1F1E9]).len(), 2);
        assert_eq!(clusters(&[0x1F1E6, 0x1F1E7, 0x1F1E8, 0x1F1E9, 0x1F1EA]).len(), 3);
        // A flag is two cells wide; so is a lone half of one.
        assert_eq!(cluster_widths(&[0x1F1E6, 0x1F1E7, 0x1F1E8]), vec![2, 2]);
        // Text either side does not confuse the parity.
        assert_eq!(clusters(&['x' as u32, 0x1F1E6, 0x1F1E7, 'y' as u32]).len(), 3);
    }

    #[test]
    fn break_emoji_zwj_sequences() {
        // 👨‍👩‍👧 family: man ZWJ woman ZWJ girl is a single cluster.
        let family = [0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467];
        assert_eq!(clusters(&family).len(), 1);
        assert_eq!(cluster_widths(&family), vec![2]);

        // Emoji + variation selector + ZWJ + emoji + variation selector.
        let pirate = [0x1F3F4, 0x200D, 0x2620, 0xFE0F];
        assert_eq!(clusters(&pirate).len(), 1);

        // A ZWJ that is not between pictographs still attaches (GB9), but
        // does not glue the following letter on.
        assert_eq!(clusters(&['a' as u32, 0x200D, 'b' as u32]).len(), 2);
    }

    #[test]
    fn break_keycap_and_variation_selectors() {
        // # + VS16 + combining enclosing keycap is one cluster.
        assert_eq!(clusters(&['#' as u32, 0xFE0F, 0x20E3]).len(), 1);
        // Variation selectors never start a cluster of their own.
        assert!(joins('x' as u32, 0xFE0F));
        assert!(joins(0x2764, 0xFE0F));
    }

    /// Ported from ghostty `src/unicode/grapheme.zig`,
    /// `test "grapheme break: emoji modifier"`.
    #[test]
    fn ghostty_grapheme_break_emoji_modifier() {
        // Emoji and modifier.
        let mut state = GraphemeState::default();
        assert!(!grapheme_break(0x261D, 0x1F3FF, &mut state));

        // Non-emoji and emoji modifier.
        let mut state = GraphemeState::default();
        assert!(grapheme_break(0x22, 0x1F3FF, &mut state));
    }

    /// Ported from ghostty `src/unicode/grapheme.zig`,
    /// `test "long emoji zwj sequences"`: 👩‍👩‍👧‍👦 followed by `_`.
    #[test]
    fn ghostty_long_emoji_zwj_sequences() {
        let cps = [0x1F469, 0x200D, 0x1F469, 0x200D, 0x1F467, 0x200D, 0x1F466, '_' as u32];
        let mut state = GraphemeState::default();
        for i in 0..cps.len() - 2 {
            assert!(!grapheme_break(cps[i], cps[i + 1], &mut state), "unexpected break at {i}");
        }
        // The trailing `_` breaks.
        assert!(grapheme_break(cps[cps.len() - 2], cps[cps.len() - 1], &mut state));

        assert_eq!(clusters(&cps).len(), 2);
        assert_eq!(cluster_widths(&cps), vec![2, 1]);
    }

    /// Ported from ghostty `src/unicode/grapheme.zig`, the segmentation and
    /// emoji-sequence halves of its `graphemeWidth` tests. The width-effect
    /// rules for VS15/VS16 (which can narrow a cluster) live in the printer,
    /// not here, so only the segmentation and the widest-codepoint width are
    /// checked.
    #[test]
    fn ghostty_grapheme_width_segmentation() {
        assert_eq!(cluster_widths(&['a' as u32]), vec![1]);
        assert_eq!(cluster_widths(&['a' as u32, 'b' as u32]), vec![1, 1]);
        assert_eq!(cluster_widths(&[0x1F1E6, 0x1F1E7, 0x1F1E8]), vec![2, 2]);
        assert_eq!(cluster_widths(&[0x1F1E8]), vec![2]);
        assert_eq!(cluster_widths(&[]), Vec::<u8>::new());
        // A cluster made only of combining marks has no width at all.
        assert_eq!(clusters(&[0x0301, 0x0302]).len(), 1);
        assert_eq!(cluster_widths(&[0x0301, 0x0302]), vec![0]);
        // 👋🏿 waving hand + dark skin tone: one cluster, two cells.
        assert_eq!(cluster_widths(&[0x1F44B, 0x1F3FF]), vec![2]);
        // #️⃣ keycap.
        assert_eq!(cluster_widths(&['#' as u32, 0xFE0F, 0x20E3]), vec![1]);
        // 1 + keycap without the selector still clusters.
        assert_eq!(clusters(&['1' as u32, 0x20E3]).len(), 1);
    }

    #[test]
    fn state_resets() {
        let mut state = GraphemeState::default();
        assert!(!grapheme_break(0x1F1E6, 0x1F1E7, &mut state));
        assert_ne!(state, GraphemeState::default());
        state.reset();
        assert_eq!(state, GraphemeState::default());
    }

    #[test]
    fn unicode_version_is_recorded() {
        assert_eq!(UNICODE_VERSION, "15.1.0");
    }
}
