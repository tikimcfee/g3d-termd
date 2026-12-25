//! Zero-dependency Unicode Character Database 15.1.0 display-column width,
//! UAX #29 extended grapheme cluster boundary rules, and cluster-safe string
//! truncation shared across `g3d-vt`, `glyph-font`, and `glyph-ui`.
//!
//! All consumers share one set of sorted, merged inclusive range tables in
//! `tables` so terminal cell grids (`g3d-vt`), font text shaping
//! (`glyph-font`), and UI layout (`glyph-ui`) agree on widths and cluster
//! boundaries.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::cmp::Ordering;

mod tables;

pub use tables::UNICODE_VERSION;

use tables::{
    BMP_EMOJI_PRESENTATION, EMOJI_MODIFIER_BASE, GB_CONTROL, GB_EXTEND, GB_EXTENDED_PICTOGRAPHIC, GB_PREPEND,
    GB_SPACINGMARK, INCB_CONSONANT, INCB_EXTEND, INCB_LINKER, WIDE, ZERO,
};

/// True when `cp` falls inside one of the sorted, non-overlapping inclusive ranges in `table`.
#[inline]
#[must_use]
pub fn range_contains(table: &[(u32, u32)], cp: u32) -> bool {
    table
        .binary_search_by(|&(first, last)| {
            if cp < first {
                Ordering::Greater
            } else if cp > last {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

/// Terminal / monospace cell width of a single Unicode scalar: `0`, `1`, or `2`.
///
/// - `0`: C0/C1/DEL control chars, combining marks (`Mn`/`Me`), format chars (`Cf` incl. ZWJ,
///   ZWNJ, `U+200B`, variation selectors, tag chars), Hangul V/T jamo.
/// - `2`: East Asian Wide/Fullwidth and `Emoji_Presentation` (plus standalone skin-tone modifiers).
/// - `1`: printable ASCII, soft hyphen (`U+00AD`, matching Ghostty), and all other scalars.
#[inline]
#[must_use]
pub fn char_width(cp: u32) -> u8 {
    if cp < 0x20 || (0x7F..=0x9F).contains(&cp) {
        return 0;
    }
    if cp < 0x7F {
        return 1;
    }
    if range_contains(&ZERO, cp) {
        return 0;
    }
    if range_contains(&WIDE, cp) {
        return 2;
    }
    1
}

/// True when `cp` is a BMP (`< 0x10000`) scalar with Unicode `Emoji_Presentation=Yes` (UCD 15.1.0),
/// such as `⌚`, `⌛`, `⚡`, `⛄`, `✅`, `✨`, `⭐`.
#[inline]
#[must_use]
pub fn is_bmp_emoji_presentation(cp: u32) -> bool {
    (0x231A..=0x2B55).contains(&cp) && range_contains(&BMP_EMOJI_PRESENTATION, cp)
}

/// True when `cp` has Unicode `Extended_Pictographic=Yes` (where `GCB=Other`).
#[inline]
#[must_use]
pub fn is_extended_pictographic(cp: u32) -> bool {
    range_contains(&GB_EXTENDED_PICTOGRAPHIC, cp)
}

/// True when `cp` is non-printing (control, whitespace, zero-width format/joiner,
/// variation selector, tag character, or combining mark) and therefore MUST NEVER
/// trigger on-miss OS font probing or render a `U+FFFD` replacement tofu glyph.
#[inline]
#[must_use]
pub fn is_non_printing_or_zero_width(cp: u32) -> bool {
    if cp <= 0x20 || (0x7F..=0x9F).contains(&cp) {
        return true;
    }
    if cp < 0x7F {
        return false;
    }
    if char::from_u32(cp).is_some_and(char::is_whitespace) {
        return true;
    }
    if range_contains(&ZERO, cp) {
        return true;
    }
    cp != 0x00AD && range_contains(&GB_CONTROL, cp)
}

/// True when `cluster` contains only whitespace, control, or zero-width format/selector
/// scalars (no visible ink to emit; still advances columns if whitespace).
#[must_use]
pub fn is_blank_cluster(cluster: &str) -> bool {
    cluster.chars().all(|ch| {
        let cp = ch as u32;
        ch.is_whitespace()
            || ch.is_control()
            || matches!(
                cp,
                0x034F
                    | 0x061C
                    | 0x115F..=0x1160
                    | 0x17B4..=0x17B5
                    | 0x180B..=0x180F
                    | 0x200B..=0x200F
                    | 0x202A..=0x202E
                    | 0x2060..=0x206F
                    | 0xFE00..=0xFE0F
                    | 0xFEFF
                    | 0xFFF0..=0xFFFB
                    | 0xE0000..=0xE007F
                    | 0xE0100..=0xE01EF
            )
    })
}

/// Opaque state for the incremental grapheme break state machine (tracks
/// extended-pictographic ZWJ, regional-indicator parity, and GB9c Indic conjuncts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GraphemeState {
    pub bits: u8,
}

const STATE_EXTENDED_PICTOGRAPHIC: u8 = 1 << 0;
const STATE_REGIONAL_INDICATOR: u8 = 1 << 1;
const STATE_INCB_CONSONANT: u8 = 1 << 2;
const STATE_INCB_LINKER: u8 = 1 << 3;

impl GraphemeState {
    /// Resets state to the start of a new cluster.
    #[inline]
    pub fn reset(&mut self) {
        self.bits = 0;
    }

    #[inline]
    fn get(self, mask: u8) -> bool {
        self.bits & mask != 0
    }

    #[inline]
    fn set(&mut self, mask: u8, on: bool) {
        if on {
            self.bits |= mask;
        } else {
            self.bits &= !mask;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphemeClass {
    Other,
    Cr,
    Lf,
    Control,
    Extend,
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    L,
    V,
    T,
    Lv,
    Lvt,
    ExtendedPictographic,
    EmojiModifier,
}

fn grapheme_class(cp: u32, with_controls: bool) -> GraphemeClass {
    use GraphemeClass::{
        Control, Cr, EmojiModifier, Extend, ExtendedPictographic, L, Lf, Lv, Lvt, Other, Prepend, RegionalIndicator,
        SpacingMark, T, V, Zwj,
    };

    if cp < 0x300 {
        if with_controls {
            return match cp {
                0x0D => Cr,
                0x0A => Lf,
                0x00..=0x1F | 0x7F..=0x9F | 0xAD => Control,
                0x00A9 | 0x00AE => ExtendedPictographic,
                _ => Other,
            };
        }
        return if cp < 0x20 || (0x7F..=0x9F).contains(&cp) || cp == 0xAD { Control } else { Other };
    }

    // Hangul syllables U+AC00..=U+D7A3 partition mathematically into LV ((cp - 0xAC00) % 28 == 0)
    // and LVT (remainder != 0).
    if (0xAC00..=0xD7A3).contains(&cp) {
        return if (cp - 0xAC00).is_multiple_of(28) { Lv } else { Lvt };
    }

    if cp == 0x200D {
        return Zwj;
    }
    if (0x1F3FB..=0x1F3FF).contains(&cp) {
        return EmojiModifier;
    }
    if (0x1F1E6..=0x1F1FF).contains(&cp) {
        return RegionalIndicator;
    }
    if matches!(cp, 0x1100..=0x115F | 0xA960..=0xA97C) {
        return L;
    }
    if matches!(cp, 0x1160..=0x11A7 | 0xD7B0..=0xD7C6) {
        return V;
    }
    if matches!(cp, 0x11A8..=0x11FF | 0xD7CB..=0xD7FB) {
        return T;
    }
    if range_contains(&GB_EXTEND, cp) {
        return Extend;
    }
    if range_contains(&GB_SPACINGMARK, cp) {
        return SpacingMark;
    }
    if range_contains(&GB_PREPEND, cp) {
        return Prepend;
    }
    if range_contains(&GB_CONTROL, cp) {
        return Control;
    }
    if range_contains(&GB_EXTENDED_PICTOGRAPHIC, cp) {
        return ExtendedPictographic;
    }
    Other
}

/// Ghostty-aligned VT `grapheme_break_no_control` for mode 2027 terminal cells.
///
/// GB3/GB4/GB5 (CR/LF/Control) are omitted because the VT stream layer dispatches C0/C1
/// controls before printing, and skin-tone modifiers attach only to `Emoji_Modifier_Base`.
#[must_use]
pub fn grapheme_break_vt(cp1: u32, cp2: u32, state: &mut GraphemeState) -> bool {
    use GraphemeClass::{
        EmojiModifier, Extend, ExtendedPictographic, L, Lv, Lvt, Prepend, RegionalIndicator, SpacingMark, T, V, Zwj,
    };

    let c1 = grapheme_class(cp1, false);
    let c2 = grapheme_class(cp2, false);

    if !state.get(STATE_EXTENDED_PICTOGRAPHIC) && c1 == ExtendedPictographic {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, true);
    }

    update_incb(cp1, state);

    if c1 == L && matches!(c2, L | V | Lv | Lvt) {
        return false;
    }
    if matches!(c1, Lv | V) && matches!(c2, V | T) {
        return false;
    }
    if matches!(c1, Lvt | T) && c2 == T {
        return false;
    }
    if c1 == Prepend {
        return false;
    }
    if c2 == SpacingMark {
        return false;
    }
    if matches!(c2, Extend | Zwj) {
        return false;
    }
    if state.get(STATE_INCB_LINKER) && range_contains(&INCB_CONSONANT, cp2) {
        return false;
    }
    if c2 == EmojiModifier {
        return !range_contains(&EMOJI_MODIFIER_BASE, cp1);
    }
    if state.get(STATE_EXTENDED_PICTOGRAPHIC) && c1 == Zwj && c2 == ExtendedPictographic {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, false);
        return false;
    }
    if c1 == RegionalIndicator && c2 == RegionalIndicator {
        let paired = state.get(STATE_REGIONAL_INDICATOR);
        state.set(STATE_REGIONAL_INDICATOR, !paired);
        return paired;
    }
    true
}

/// Full UAX #29 extended grapheme cluster boundary check for UI & font text runs
/// (including GB3 `CR x LF` and GB4/GB5 control breaks, plus Ghostty skin-tone refinement).
///
/// Returns `(breaks, joined_zwj_emoji)` where `joined_zwj_emoji` is `true` when GB11 joined
/// an `Extended_Pictographic` across a `ZWJ`.
#[must_use]
pub fn grapheme_break_text(cp1: u32, cp2: u32, state: &mut GraphemeState) -> (bool, bool) {
    use GraphemeClass::{
        Control, Cr, EmojiModifier, Extend, ExtendedPictographic, L, Lf, Lv, Lvt, Prepend, RegionalIndicator,
        SpacingMark, T, V, Zwj,
    };

    let c1 = grapheme_class(cp1, true);
    let c2 = grapheme_class(cp2, true);

    // GB11 bookkeeping: `Extended_Pictographic (Extend | EmojiModifier)* ZWJ x Extended_Pictographic`.
    let ext_pict_before_zwj = state.get(STATE_EXTENDED_PICTOGRAPHIC) && c1 == Zwj;
    if c1 == ExtendedPictographic {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, true);
    } else if !matches!(c1, Extend | EmojiModifier) {
        state.set(STATE_EXTENDED_PICTOGRAPHIC, false);
    }

    update_incb(cp1, state);

    // GB3: CR x LF
    if c1 == Cr && c2 == Lf {
        return (false, false);
    }
    // GB4 & GB5: break around Control / CR / LF.
    if matches!(c1, Control | Cr | Lf) || matches!(c2, Control | Cr | Lf) {
        return (true, false);
    }
    // GB6..GB8: Hangul jamo / syllables.
    if c1 == L && matches!(c2, L | V | Lv | Lvt) {
        return (false, false);
    }
    if matches!(c1, Lv | V) && matches!(c2, V | T) {
        return (false, false);
    }
    if matches!(c1, Lvt | T) && c2 == T {
        return (false, false);
    }
    // GB9b, GB9a, GB9.
    if c1 == Prepend || c2 == SpacingMark || matches!(c2, Extend | Zwj) {
        return (false, false);
    }
    // GB9c: Indic conjuncts.
    if state.get(STATE_INCB_LINKER) && range_contains(&INCB_CONSONANT, cp2) {
        return (false, false);
    }
    // Skin-tone modifier joins Emoji_Modifier_Base (or VS16 after Extended_Pictographic).
    if c2 == EmojiModifier {
        let joins_base =
            range_contains(&EMOJI_MODIFIER_BASE, cp1) || (cp1 == 0xFE0F && state.get(STATE_EXTENDED_PICTOGRAPHIC));
        return (!joins_base, false);
    }
    // GB11: Extended_Pictographic (Extend | EmojiModifier)* ZWJ x Extended_Pictographic.
    if ext_pict_before_zwj && c2 == ExtendedPictographic {
        return (false, true);
    }
    // GB12/GB13: Regional Indicator pairs.
    if c1 == RegionalIndicator && c2 == RegionalIndicator {
        let paired = state.get(STATE_REGIONAL_INDICATOR);
        state.set(STATE_REGIONAL_INDICATOR, !paired);
        return (paired, false);
    }
    (true, false)
}

#[inline]
fn update_incb(cp1: u32, state: &mut GraphemeState) {
    let in_conjunct = state.bits & (STATE_INCB_CONSONANT | STATE_INCB_LINKER) != 0;
    if cp1 < 0x300 {
        state.set(STATE_INCB_CONSONANT | STATE_INCB_LINKER, false);
    } else if range_contains(&INCB_CONSONANT, cp1) {
        state.set(STATE_INCB_CONSONANT, true);
        state.set(STATE_INCB_LINKER, false);
    } else if in_conjunct && range_contains(&INCB_LINKER, cp1) {
        state.set(STATE_INCB_LINKER, true);
    } else if !(in_conjunct && range_contains(&INCB_EXTEND, cp1)) {
        state.set(STATE_INCB_CONSONANT | STATE_INCB_LINKER, false);
    }
}

/// Display-column width (`0`, `1`, or `2`) of a single grapheme cluster slice.
#[must_use]
pub fn cluster_display_width(cluster: &str) -> u8 {
    let mut chars = cluster.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    let first_cp = first as u32;
    let Some(second) = chars.next() else {
        return char_width(first_cp);
    };

    if first_cp < 0x20 || (0x7F..=0x9F).contains(&first_cp) {
        return 0;
    }

    let mut has_vs15 = second == '\u{FE0E}';
    let mut has_vs16 = second == '\u{FE0F}';
    let mut has_zwj = second == '\u{200D}';
    let mut has_keycap = second == '\u{20E3}';
    let mut has_skin_tone = (0x1F3FB..=0x1F3FF).contains(&(second as u32));
    let mut has_tag = (0xE0020..=0xE007F).contains(&(second as u32));
    let mut max_width = char_width(first_cp).max(char_width(second as u32));

    for ch in chars {
        let cp = ch as u32;
        if cp == 0xFE0E {
            has_vs15 = true;
        } else if cp == 0xFE0F {
            has_vs16 = true;
        } else if cp == 0x200D {
            has_zwj = true;
        } else if cp == 0x20E3 {
            has_keycap = true;
        } else if (0x1F3FB..=0x1F3FF).contains(&cp) {
            has_skin_tone = true;
        } else if (0xE0020..=0xE007F).contains(&cp) {
            has_tag = true;
        }
        max_width = max_width.max(char_width(cp));
    }

    if has_vs15 {
        let base_wide_cjk = first_cp >= 0x2E80 && !is_extended_pictographic(first_cp) && char_width(first_cp) == 2;
        return if base_wide_cjk { 2 } else { 1 };
    }
    if has_keycap && matches!(first, '#' | '*' | '0'..='9') {
        return 2;
    }
    if (0x1F1E6..=0x1F1FF).contains(&first_cp) && (0x1F1E6..=0x1F1FF).contains(&(second as u32)) {
        return 2;
    }
    if is_extended_pictographic(first_cp) && (has_vs16 || has_zwj || has_skin_tone || has_tag) {
        return 2;
    }
    max_width.min(2)
}

/// Zero-allocation iterator over extended grapheme clusters in `text` as `&str` slices.
#[inline]
#[must_use]
pub fn text_grapheme_clusters(text: &str) -> TextGraphemeClusters<'_> {
    TextGraphemeClusters { rest: text }
}

/// Iterator yielding each extended grapheme cluster `&str` slice without allocating.
#[derive(Clone, Debug)]
pub struct TextGraphemeClusters<'a> {
    rest: &'a str,
}

impl<'a> Iterator for TextGraphemeClusters<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let mut iter = self.rest.char_indices();
        let (_, first) = iter.next()?;
        let mut prev_cp = first as u32;
        let mut state = GraphemeState::default();
        let mut end = self.rest.len();

        for (idx, ch) in iter {
            let cp = ch as u32;
            if grapheme_break_text(prev_cp, cp, &mut state).0 {
                end = idx;
                break;
            }
            prev_cp = cp;
        }

        let (head, tail) = self.rest.split_at(end);
        self.rest = tail;
        Some(head)
    }
}

/// Total display-column width of `text` as `u32` (for font layout & text runs).
#[must_use]
pub fn text_display_cols(text: &str) -> u32 {
    if text.is_ascii() {
        return text.bytes().filter(|&b| (0x20..0x7F).contains(&b)).count() as u32;
    }
    text_grapheme_clusters(text).map(|c| u32::from(cluster_display_width(c))).sum()
}

/// Common single-column non-combining UI glyphs guaranteed width 1 when followed by printable
/// ASCII or end-of-string.
#[inline]
const fn is_fast_narrow_scalar(cp: u32) -> bool {
    (cp >= 0x20 && cp < 0x7F)
        || matches!(
            cp,
            0x00B7 | 0x00D7 | 0x2013 | 0x2014 | 0x2026 | 0x2191 | 0x2193 | 0x21B5 | 0x25B8 | 0x25BE | 0x25CF
        )
}

/// Iterates over the extended grapheme clusters of `s`, yielding `(cluster_slice, col_width)`
/// pairs without allocating.
#[inline]
#[must_use]
pub fn grapheme_clusters(s: &str) -> GraphemeClusters<'_> {
    GraphemeClusters { rest: s }
}

/// Zero-allocation iterator yielding `(cluster, display_cols)` pairs for each extended
/// grapheme cluster in a string slice.
#[derive(Clone, Debug)]
pub struct GraphemeClusters<'a> {
    rest: &'a str,
}

impl<'a> Iterator for GraphemeClusters<'a> {
    type Item = (&'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let mut chars = self.rest.char_indices();
        let (_, first) = chars.next()?;
        let first_cp = first as u32;
        let mut end = first.len_utf8();

        if is_fast_narrow_scalar(first_cp) {
            match self.rest.as_bytes().get(end) {
                None => {
                    let cluster = &self.rest[..end];
                    self.rest = &self.rest[end..];
                    return Some((cluster, 1));
                }
                Some(&b) if (0x20..0x7F).contains(&b) => {
                    let cluster = &self.rest[..end];
                    self.rest = &self.rest[end..];
                    return Some((cluster, 1));
                }
                Some(_) => {}
            }
        }

        let mut state = GraphemeState::default();
        let mut prev_cp = first_cp;
        let mut max_w = char_width(first_cp);
        let mut has_zwj_emoji = false;
        let mut has_keycap_mark = false;
        let mut last_emoji_vs: Option<u32> = None;

        for (byte_idx, ch) in chars {
            let cp = ch as u32;
            let (breaks, joined_zwj_emoji) = grapheme_break_text(prev_cp, cp, &mut state);
            if breaks {
                break;
            }
            if joined_zwj_emoji {
                has_zwj_emoji = true;
            }
            if cp == 0x20E3 {
                has_keycap_mark = true;
            }
            if cp == 0xFE0F || cp == 0xFE0E {
                last_emoji_vs = Some(cp);
            }
            let w = char_width(cp);
            if w > max_w {
                max_w = w;
            }
            end = byte_idx + ch.len_utf8();
            prev_cp = cp;
        }

        let cluster = &self.rest[..end];
        self.rest = &self.rest[end..];
        let width = if has_zwj_emoji
            || (has_keycap_mark && last_emoji_vs == Some(0xFE0F) && matches!(first_cp, 0x30..=0x39 | 0x23 | 0x2A))
        {
            2
        } else if let Some(vs) = last_emoji_vs {
            if is_extended_pictographic(first_cp) { if vs == 0xFE0F { 2 } else { 1 } } else { usize::from(max_w) }
        } else {
            usize::from(max_w)
        };
        Some((cluster, width))
    }
}

/// Returns the monospace display-column width of `s`.
#[must_use]
pub fn display_width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return s.len();
    }
    if s.is_ascii() {
        return s.bytes().filter(|&b| (0x20..0x7F).contains(&b)).count();
    }
    grapheme_clusters(s).map(|(_, width)| width).sum()
}

/// Returns the longest prefix of `s` whose [`display_width`] is at most `max_cols`, never
/// splitting inside a UTF-8 codepoint or extended grapheme cluster.
#[must_use]
pub fn truncate_to_cols(s: &str, max_cols: usize) -> &str {
    if max_cols == 0 || s.is_empty() {
        return "";
    }
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        return &s[..s.len().min(max_cols)];
    }

    let base_ptr = s.as_ptr() as usize;
    let mut used = 0usize;
    let mut end_byte = 0usize;
    for (cluster, width) in grapheme_clusters(s) {
        if used + width > max_cols {
            break;
        }
        used += width;
        end_byte = (cluster.as_ptr() as usize - base_ptr) + cluster.len();
    }
    &s[..end_byte]
}

/// Truncates `s` to fit within `max_cols` display columns, appending `"…"` (`U+2026`, width 1)
/// only when truncation occurs. Returns `Cow::Borrowed(s)` without allocating when it fits.
#[must_use]
pub fn truncate_with_ellipsis(s: &str, max_cols: usize) -> Cow<'_, str> {
    if s.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        if s.len() <= max_cols {
            return Cow::Borrowed(s);
        }
        if max_cols == 0 {
            return Cow::Borrowed("");
        }
        let prefix = &s[..max_cols - 1];
        let mut out = String::with_capacity(prefix.len() + '…'.len_utf8());
        out.push_str(prefix);
        out.push('…');
        return Cow::Owned(out);
    }

    let base_ptr = s.as_ptr() as usize;
    let keep_budget = max_cols.saturating_sub(1);
    let mut used = 0usize;
    let mut keep_end_byte = 0usize;
    for (cluster, width) in grapheme_clusters(s) {
        if used + width > max_cols {
            if max_cols == 0 {
                return Cow::Borrowed("");
            }
            let prefix = &s[..keep_end_byte];
            let mut out = String::with_capacity(prefix.len() + '…'.len_utf8());
            out.push_str(prefix);
            out.push('…');
            return Cow::Owned(out);
        }
        used += width;
        if used <= keep_budget {
            keep_end_byte = (cluster.as_ptr() as usize - base_ptr) + cluster.len();
        }
    }
    Cow::Borrowed(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_sorted_and_merged() {
        for (name, table) in [
            ("WIDE", &WIDE[..]),
            ("ZERO", &ZERO[..]),
            ("GB_EXTEND", &GB_EXTEND[..]),
            ("GB_SPACINGMARK", &GB_SPACINGMARK[..]),
            ("GB_PREPEND", &GB_PREPEND[..]),
            ("GB_CONTROL", &GB_CONTROL[..]),
            ("GB_EXTENDED_PICTOGRAPHIC", &GB_EXTENDED_PICTOGRAPHIC[..]),
            ("EMOJI_MODIFIER_BASE", &EMOJI_MODIFIER_BASE[..]),
            ("INCB_CONSONANT", &INCB_CONSONANT[..]),
            ("INCB_LINKER", &INCB_LINKER[..]),
            ("INCB_EXTEND", &INCB_EXTEND[..]),
            ("BMP_EMOJI_PRESENTATION", &BMP_EMOJI_PRESENTATION[..]),
        ] {
            assert!(!table.is_empty(), "{name} is empty");
            for (i, &(first, last)) in table.iter().enumerate() {
                assert!(first <= last, "{name}[{i}] is inverted");
                assert!(last <= 0x10_FFFF, "{name}[{i}] is out of range");
                if i > 0 {
                    assert!(table[i - 1].1 + 1 < first, "{name}[{i}] touches or overlaps predecessor");
                }
            }
        }
    }

    #[test]
    fn hangul_syllable_math_partitions_block_cleanly() {
        let mut lv = 0usize;
        let mut lvt = 0usize;
        for cp in 0xAC00..=0xD7A3u32 {
            match grapheme_class(cp, false) {
                GraphemeClass::Lv => lv += 1,
                GraphemeClass::Lvt => lvt += 1,
                other => panic!("U+{cp:04X} unexpected class {other:?}"),
            }
        }
        assert_eq!(lv, 399);
        assert_eq!(lvt, 399 * 27);
    }

    #[test]
    fn unicode_version_matches_ucd_15_1() {
        assert_eq!(UNICODE_VERSION, "15.1.0");
    }

    #[test]
    fn text_grapheme_clusters_pin_vs16_skin_tone_and_strict_gb11() {
        // Emoji + VS16 + skin tone modifier stays a single 2-column cluster under UAX #29.
        let heart_tone = "\u{2764}\u{FE0F}\u{1F3FB}";
        let clusters: Vec<&str> = text_grapheme_clusters(heart_tone).collect();
        assert_eq!(clusters, vec![heart_tone]);
        assert_eq!(display_width(heart_tone), 2);

        // Malformed double-ZWJ breaks GB11 rather than fusing across an extra ZWJ.
        let double_zwj = "\u{1F468}\u{200D}\u{200D}\u{1F469}";
        let parts: Vec<&str> = text_grapheme_clusters(double_zwj).collect();
        assert_eq!(parts.len(), 2);

        // SpacingMark between pictograph and ZWJ resets GB11 state cleanly.
        let spacing_before_zwj = "\u{1F468}\u{0903}\u{200D}\u{1F469}";
        let parts: Vec<&str> = text_grapheme_clusters(spacing_before_zwj).collect();
        assert_eq!(parts.len(), 2);
    }
}
