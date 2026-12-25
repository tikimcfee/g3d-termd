//! Cell style attributes.
//!
//! `StyleFlags` bit positions match `g3d_wire::cells::cell_attrs` (and
//! `term_cells::attrs`) bit-for-bit so encoding a `g3d-vt` style onto the
//! wire requires no per-bit remapping (`Style::wire_attrs`).

use crate::term::color::Rgb;

/// Underline styles; values match SGR `4:x` subparams and wire `cell_attrs`
/// bits `8..=10`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Underline {
    #[default]
    None = 0,
    Single = 1,
    Double = 2,
    Curly = 3,
    Dotted = 4,
    Dashed = 5,
}

impl Underline {
    pub const fn from_param(v: u16) -> Option<Self> {
        Some(match v {
            0 => Underline::None,
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => return None,
        })
    }
}

/// A style color: unset (use terminal default), palette-indexed (tracks
/// palette changes), or direct RGB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StyleColor {
    #[default]
    None,
    Palette(u8),
    Rgb(Rgb),
}

/// The style attributes for a cell (interned per page; `style_id == 0` is
/// always [`Style::default()`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub fg_color: StyleColor,
    pub bg_color: StyleColor,
    pub underline_color: StyleColor,
    pub flags: StyleFlags,
}

/// Packed cell attribute flags.
///
/// Bit order is identical to `g3d_wire::cells::cell_attrs` (Stage 2 `S2`):
/// - bit 0: `BOLD`
/// - bit 1: `FAINT` (wire `DIM`)
/// - bit 2: `ITALIC`
/// - bit 3: `BLINK`
/// - bit 4: `INVERSE`
/// - bit 5: `INVISIBLE` (wire `CONCEAL`)
/// - bit 6: `STRIKETHROUGH` (wire `STRIKE`)
/// - bit 7: `OVERLINE`
/// - bits 8..=10: [`Underline`] discriminant (`0..=5`)
/// - bit 11: `UNDERLINE_COLOR` (derived in [`Style::wire_attrs`] when
///   `underline_color != StyleColor::None`; not stored in `StyleFlags`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StyleFlags(pub u16);

impl StyleFlags {
    pub const BOLD: u16 = 1 << 0;
    pub const FAINT: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const BLINK: u16 = 1 << 3;
    pub const INVERSE: u16 = 1 << 4;
    pub const INVISIBLE: u16 = 1 << 5;
    pub const STRIKETHROUGH: u16 = 1 << 6;
    pub const OVERLINE: u16 = 1 << 7;
    pub const UNDERLINE_SHIFT: u16 = 8;
    pub const UNDERLINE_MASK: u16 = 0x7 << Self::UNDERLINE_SHIFT;
    pub const UNDERLINE_COLOR: u16 = 1 << 11;

    #[inline]
    pub const fn has(self, flag: u16) -> bool {
        self.0 & flag != 0
    }

    #[inline]
    pub fn set(&mut self, flag: u16, on: bool) {
        if on {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }

    #[inline]
    pub const fn underline(self) -> Underline {
        match (self.0 & Self::UNDERLINE_MASK) >> Self::UNDERLINE_SHIFT {
            1 => Underline::Single,
            2 => Underline::Double,
            3 => Underline::Curly,
            4 => Underline::Dotted,
            5 => Underline::Dashed,
            _ => Underline::None,
        }
    }

    #[inline]
    pub fn set_underline(&mut self, u: Underline) {
        self.0 = (self.0 & !Self::UNDERLINE_MASK) | ((u as u16) << Self::UNDERLINE_SHIFT);
    }
}

impl Style {
    #[inline]
    pub const fn is_default(&self) -> bool {
        matches!(self.fg_color, StyleColor::None)
            && matches!(self.bg_color, StyleColor::None)
            && matches!(self.underline_color, StyleColor::None)
            && self.flags.0 == 0
    }

    /// Background-only erase style (BCE): retains `bg_color` and clears all
    /// foreground/underline/attribute state.
    #[inline]
    pub const fn blank_bg(&self) -> Self {
        Self {
            fg_color: StyleColor::None,
            bg_color: self.bg_color,
            underline_color: StyleColor::None,
            flags: StyleFlags(0),
        }
    }

    /// Wire-ready `cell_attrs` bitmask (`StyleFlags` plus derived
    /// `UNDERLINE_COLOR` bit 11 when `underline_color` is set).
    #[inline]
    pub const fn wire_attrs(&self) -> u16 {
        let ul_color = if matches!(self.underline_color, StyleColor::None) { 0 } else { StyleFlags::UNDERLINE_COLOR };
        (self.flags.0 & !StyleFlags::UNDERLINE_COLOR) | ul_color
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underline_bits() {
        let mut f = StyleFlags::default();
        f.set(StyleFlags::BOLD, true);
        f.set_underline(Underline::Curly);
        assert!(f.has(StyleFlags::BOLD));
        assert_eq!(f.underline(), Underline::Curly);
        f.set_underline(Underline::None);
        assert!(f.has(StyleFlags::BOLD));
        assert_eq!(f.underline(), Underline::None);
    }

    /// Unit contract (`S2`): `StyleFlags` bit positions and `Style::wire_attrs`
    /// match `g3d_wire::cells::cell_attrs` bit-for-bit.
    #[test]
    fn style_flags_match_wire_cell_attrs_layout() {
        assert_eq!(StyleFlags::BOLD, 1 << 0);
        assert_eq!(StyleFlags::FAINT, 1 << 1);
        assert_eq!(StyleFlags::ITALIC, 1 << 2);
        assert_eq!(StyleFlags::BLINK, 1 << 3);
        assert_eq!(StyleFlags::INVERSE, 1 << 4);
        assert_eq!(StyleFlags::INVISIBLE, 1 << 5);
        assert_eq!(StyleFlags::STRIKETHROUGH, 1 << 6);
        assert_eq!(StyleFlags::OVERLINE, 1 << 7);
        assert_eq!(StyleFlags::UNDERLINE_SHIFT, 8);
        assert_eq!(StyleFlags::UNDERLINE_MASK, 7 << 8);
        assert_eq!(StyleFlags::UNDERLINE_COLOR, 1 << 11);

        let mut s = Style { underline_color: StyleColor::Palette(9), ..Default::default() };
        s.flags.set(StyleFlags::FAINT, true);
        s.flags.set(StyleFlags::ITALIC, true);
        s.flags.set_underline(Underline::Dashed);
        assert_eq!(s.wire_attrs(), (1 << 1) | (1 << 2) | (5 << 8) | (1 << 11));
    }
}
