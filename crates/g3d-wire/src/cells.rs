//! Binary `CELLS` (`0x86`) cell-delta wire codec (protocol 1.11, feature `cells`).
//!
//! Layout is defined in `docs/PROTOCOL.md` ("`CELLS` (daemon -> client)").
//! All multi-byte integers are little-endian. The decoder validates every length,
//! reserved field, UTF-8 string, Unicode scalar, and table index without panicking
//! or over-allocating on untrusted cross-host input.

use crate::frame::{HEADER_LEN, put_header, ty};
use std::fmt;

/// Current wire layout version of the `CELLS` body (`header.format_ver`).
pub const CELLS_FORMAT_VER: u8 = 1;
/// Size in bytes of the fixed `CELLS` payload header (`seq` through `dirty_row_count`).
pub const CELLS_HEADER_LEN: usize = 32;
/// Size in bytes of the per-subscriber prefix (`seq` + `frame_id`).
pub const CELLS_PREFIX_LEN: usize = 16;
/// Byte offset of `CellsHeader::flags` (`u32`, little-endian) inside a `CELLS` payload
/// (`seq: u64` + `frame_id: u64` + `cols: u16` + `rows: u16`).
pub const CELLS_FLAGS_OFFSET: usize = CELLS_PREFIX_LEN + 2 + 2;
/// `WireCell::content` values at or above this index `CellsFrame::clusters` (`content - CELLS_CLUSTER_BASE`).
pub const CELLS_CLUSTER_BASE: u32 = 0x11_0000;
/// Maximum terminal grid width accepted on the wire.
pub const CELLS_MAX_COLS: u16 = 4096;
/// Maximum terminal grid height accepted on the wire.
pub const CELLS_MAX_ROWS: u16 = 4096;
/// Maximum UTF-8 byte length of one grapheme cluster entry.
pub const CELLS_MAX_CLUSTER_BYTES: usize = 1024;
/// Maximum UTF-8 byte length of one OSC 8 hyperlink URI entry.
pub const CELLS_MAX_URI_BYTES: usize = 4096;
/// Maximum number of OSC 4 palette override entries.
pub const CELLS_MAX_PALETTE_ENTRIES: usize = 256;

/// `CellsHeader::flags` bitmask constants.
pub mod cells_flags {
    /// Full screen replacement (`frame_id` MUST be 1). Omitted rows are default-styled blank unwrapped rows.
    pub const FULL: u32 = 1 << 0;
    /// Scrollback slice (`Op::View`), not the live active screen. Always paired with `FULL`.
    pub const VIEW: u32 = 1 << 1;
    /// `Mode::SYNC_OUTPUT` (DECSET 2026) is active at `seq`.
    pub const SYNC_ACTIVE: u32 = 1 << 2;
    /// `ColorOverrides` section is present.
    pub const HAS_COLORS: u32 = 1 << 3;
    /// `HyperlinkSection` is present.
    pub const HAS_HYPERLINKS: u32 = 1 << 4;
    /// `ScrollShift` section is present (delta frames only; never paired with `FULL`).
    pub const HAS_SCROLL: u32 = 1 << 5;
    /// `DECSCNM` (`Mode::REVERSE_COLORS`, `?5h`) is active at `seq`.
    pub const REVERSE_VIDEO: u32 = 1 << 6;
    /// (1.14) Set on a subscriber's live `CELLS` frame when at least one synchronized update
    /// (`DECSET 2026`) opened on the terminal since the last live `CELLS` frame sent to that
    /// subscriber (or before its initial `FULL`). Per-episode rather than permanent: subsequent
    /// frames without a new `DECSET 2026` open carry `0`, so a viewer that backs off its clear
    /// hold for plain programs is not re-latched until a program opens another update.
    pub const USES_SYNC: u32 = 1 << 7;
    /// All flags defined by format version 1.
    pub const KNOWN_MASK: u32 =
        FULL | VIEW | SYNC_ACTIVE | HAS_COLORS | HAS_HYPERLINKS | HAS_SCROLL | REVERSE_VIDEO | USES_SYNC;
}

/// `CellsHeader::cursor_flags` bitmask constants.
pub mod cursor_flags {
    /// Cursor is visible inside the viewport (`!VIEW && cursor.visible && viewport_has_value`).
    pub const VISIBLE: u8 = 1 << 0;
    /// Cursor blink is enabled.
    pub const BLINK: u8 = 1 << 1;
    /// Cursor sits on the trailing half of a wide character.
    pub const WIDE_TAIL: u8 = 1 << 2;
    /// Bit shift for the 3-bit cursor shape (`0=Block, 1=Bar, 2=Underline, 3=BlockHollow`).
    pub const SHAPE_SHIFT: u8 = 3;
    /// Bit mask for the 3-bit cursor shape field.
    pub const SHAPE_MASK: u8 = 0x07 << SHAPE_SHIFT;
    /// Terminal is in password-input mode.
    pub const PASSWORD_INPUT: u8 = 1 << 6;
    /// Reserved bit (must be 0).
    pub const RESERVED_MASK: u8 = 1 << 7;
}

/// `WireRow::flags` bitmask constants.
pub mod row_flags {
    /// Row continues on the next row (soft-wrapped line).
    pub const SOFT_WRAPPED: u8 = 1 << 0;
    /// All flags defined by format version 1.
    pub const KNOWN_MASK: u8 = SOFT_WRAPPED;
}

/// `WireStyle::attrs` bitmask constants (bit-for-bit identical to `term_cells::attrs`).
pub mod cell_attrs {
    pub const BOLD: u16 = 1 << 0;
    pub const DIM: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const BLINK: u16 = 1 << 3;
    pub const INVERSE: u16 = 1 << 4;
    pub const CONCEAL: u16 = 1 << 5;
    pub const STRIKE: u16 = 1 << 6;
    pub const OVERLINE: u16 = 1 << 7;
    pub const UNDERLINE_SHIFT: u16 = 8;
    pub const UNDERLINE_MASK: u16 = 7 << UNDERLINE_SHIFT;
    pub const UNDERLINE_COLOR: u16 = 1 << 11;
    pub const RESERVED_MASK: u16 = 0xF000;

    pub const UNDERLINE_NONE: u16 = 0;
    pub const UNDERLINE_SINGLE: u16 = 1;
    pub const UNDERLINE_DOUBLE: u16 = 2;
    pub const UNDERLINE_CURLY: u16 = 3;
    pub const UNDERLINE_DOTTED: u16 = 4;
    pub const UNDERLINE_DASHED: u16 = 5;
    pub const UNDERLINE_MAX: u16 = 5;
}

/// Cursor visual shape encoded in `cursor_flags` bits `3..5`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WireCursorShape {
    #[default]
    Block = 0,
    Bar = 1,
    Underline = 2,
    BlockHollow = 3,
}

impl WireCursorShape {
    pub const fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::Block),
            1 => Some(Self::Bar),
            2 => Some(Self::Underline),
            3 => Some(Self::BlockHollow),
            _ => None,
        }
    }
}

/// Semantic cell/override color (4 bytes on the wire).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorSpec {
    /// Theme default (`fg`/`bg`/cursor) or "same as fg" (`ul`). Wire tag `0`.
    #[default]
    Default,
    /// 256-color palette index (`0..=255`). Wire tag `1`.
    Palette(u8),
    /// Direct 24-bit sRGB color. Wire tag `2`.
    Rgb(u8, u8, u8),
}

impl ColorSpec {
    pub const WIRE_LEN: usize = 4;

    pub const fn to_bytes(self) -> [u8; 4] {
        match self {
            ColorSpec::Default => [0, 0, 0, 0],
            ColorSpec::Palette(idx) => [1, idx, 0, 0],
            ColorSpec::Rgb(r, g, b) => [2, r, g, b],
        }
    }

    pub fn from_bytes(b: [u8; 4]) -> Result<Self, CellsError> {
        match b[0] {
            0 => {
                if b[1] != 0 || b[2] != 0 || b[3] != 0 {
                    return Err(CellsError::NonZeroReserved("ColorSpec::Default padding"));
                }
                Ok(ColorSpec::Default)
            }
            1 => {
                if b[2] != 0 || b[3] != 0 {
                    return Err(CellsError::NonZeroReserved("ColorSpec::Palette padding"));
                }
                Ok(ColorSpec::Palette(b[1]))
            }
            2 => Ok(ColorSpec::Rgb(b[1], b[2], b[3])),
            tag => Err(CellsError::InvalidColorTag(tag)),
        }
    }
}

/// Fixed 32-byte `CELLS` payload header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellsHeader {
    pub seq: u64,
    pub frame_id: u64,
    pub cols: u16,
    pub rows: u16,
    pub flags: u32,
    pub cursor_col: u16,
    pub cursor_row: u16,
    pub cursor_flags: u8,
    pub format_ver: u8,
    pub dirty_row_count: u16,
}

impl CellsHeader {
    pub const fn is_full(&self) -> bool {
        self.flags & cells_flags::FULL != 0
    }

    pub const fn is_view(&self) -> bool {
        self.flags & cells_flags::VIEW != 0
    }

    pub const fn is_sync_active(&self) -> bool {
        self.flags & cells_flags::SYNC_ACTIVE != 0
    }

    /// (1.14) [`cells_flags::USES_SYNC`].
    pub const fn uses_sync(&self) -> bool {
        self.flags & cells_flags::USES_SYNC != 0
    }

    pub const fn is_reverse_video(&self) -> bool {
        self.flags & cells_flags::REVERSE_VIDEO != 0
    }

    pub const fn cursor_visible(&self) -> bool {
        self.cursor_flags & cursor_flags::VISIBLE != 0
    }

    pub const fn cursor_blink(&self) -> bool {
        self.cursor_flags & cursor_flags::BLINK != 0
    }

    pub const fn cursor_wide_tail(&self) -> bool {
        self.cursor_flags & cursor_flags::WIDE_TAIL != 0
    }

    pub const fn cursor_password_input(&self) -> bool {
        self.cursor_flags & cursor_flags::PASSWORD_INPUT != 0
    }

    pub const fn cursor_shape(&self) -> Option<WireCursorShape> {
        WireCursorShape::from_bits((self.cursor_flags & cursor_flags::SHAPE_MASK) >> cursor_flags::SHAPE_SHIFT)
    }

    pub const fn pack_cursor_flags(
        visible: bool,
        blink: bool,
        wide_tail: bool,
        shape: WireCursorShape,
        password_input: bool,
    ) -> u8 {
        (if visible { cursor_flags::VISIBLE } else { 0 })
            | (if blink { cursor_flags::BLINK } else { 0 })
            | (if wide_tail { cursor_flags::WIDE_TAIL } else { 0 })
            | ((shape as u8) << cursor_flags::SHAPE_SHIFT)
            | (if password_input { cursor_flags::PASSWORD_INPUT } else { 0 })
    }
}

/// Optional vertical scroll shift (8 bytes, present iff `HAS_SCROLL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollShift {
    pub top: u16,
    pub bottom: u16,
    pub delta: i16,
}

/// One program-overridden OSC 4 palette entry (4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaletteOverride {
    pub idx: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Optional OSC 4 / 10 / 11 / 12 color-override section (present iff `HAS_COLORS`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColorOverrides {
    /// `ColorSpec::Default` (theme default) or `ColorSpec::Rgb` (OSC 10).
    pub fg: ColorSpec,
    /// `ColorSpec::Default` (theme default) or `ColorSpec::Rgb` (OSC 11).
    pub bg: ColorSpec,
    /// `ColorSpec::Default` (theme default) or `ColorSpec::Rgb` (OSC 12).
    pub cursor: ColorSpec,
    /// Complete current set of program-modified OSC 4 entries, strictly ascending by `idx`.
    pub palette: Vec<PaletteOverride>,
}

/// One deduplicated style table entry (16 bytes on the wire).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WireStyle {
    pub fg: ColorSpec,
    pub bg: ColorSpec,
    pub ul: ColorSpec,
    pub attrs: u16,
}

impl WireStyle {
    pub const WIRE_LEN: usize = 16;
    pub const DEFAULT: Self = Self { fg: ColorSpec::Default, bg: ColorSpec::Default, ul: ColorSpec::Default, attrs: 0 };
}

/// One cell inside a `WireRow` (8 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WireCell {
    /// `0` = blank; `1..0x11_0000` = Unicode scalar; `>= 0x11_0000` = `CELLS_CLUSTER_BASE + cluster_idx`.
    pub content: u32,
    /// Index into `CellsFrame::styles`.
    pub style_idx: u16,
    /// `1` = narrow, `2` = wide head, `0` = wide tail (spacer).
    pub width: u8,
}

impl WireCell {
    pub const WIRE_LEN: usize = 8;
    pub const BLANK: Self = Self { content: 0, style_idx: 0, width: 1 };
}

/// One dirty row record in a `CELLS` frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireRow {
    pub row_y: u16,
    pub flags: u8,
    pub cells: Vec<WireCell>,
}

impl WireRow {
    pub const fn is_soft_wrapped(&self) -> bool {
        self.flags & row_flags::SOFT_WRAPPED != 0
    }
}

/// One contiguous OSC 8 hyperlink span on a single row (8 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireLinkSpan {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    pub uri_idx: u16,
}

/// Optional OSC 8 hyperlink section (present iff `HAS_HYPERLINKS`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WireHyperlinks {
    pub uris: Vec<String>,
    pub spans: Vec<WireLinkSpan>,
}

/// A complete decoded or encodable `CELLS` (`0x86`) payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellsFrame {
    pub header: CellsHeader,
    pub scroll: Option<ScrollShift>,
    pub colors: Option<ColorOverrides>,
    pub styles: Vec<WireStyle>,
    pub rows: Vec<WireRow>,
    pub clusters: Vec<String>,
    pub hyperlinks: Option<WireHyperlinks>,
}

/// Why a `CELLS` payload failed validation during encode or decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellsError {
    Truncated { need: usize, have: usize },
    TrailingBytes(usize),
    UnsupportedFormatVer(u8),
    UnknownFlags(u32),
    InvalidFlagCombination(&'static str),
    InvalidFrameId(u64),
    InvalidDims { cols: u16, rows: u16 },
    InvalidCursor { col: u16, row: u16, cols: u16, rows: u16, flags: u8 },
    InvalidScroll { top: u16, bottom: u16, delta: i16, rows: u16 },
    InvalidColorTag(u8),
    InvalidOverrideColor(&'static str),
    TooManyPaletteOverrides(usize),
    UnsortedPaletteOverride { prev: u8, cur: u8 },
    InvalidAttrs(u16),
    NonZeroReserved(&'static str),
    TooManyDirtyRows { count: usize, rows: u16 },
    DirtyRowCountMismatch { header: u16, actual: usize },
    InvalidRowY { row_y: u16, rows: u16 },
    UnsortedRowY { prev: u16, cur: u16 },
    UnknownRowFlags(u8),
    TooManyRowCells { count: usize, cols: u16 },
    InvalidCellScalar(u32),
    InvalidCellWidth(u8),
    InvalidWideTailContent(u32),
    UnpairedWideCell { row_y: u16, col: u16, width: u8 },
    StyleIndexOutOfBounds { idx: u16, count: usize },
    ClusterIndexOutOfBounds { idx: u32, count: usize },
    UnreferencedCluster { idx: u32, count: usize },
    InvalidClusterLen(usize),
    InvalidUtf8(&'static str),
    InvalidUriLen(usize),
    UriIndexOutOfBounds { idx: u16, count: usize },
    InvalidLinkSpan { row: u16, start_col: u16, end_col: u16, cols: u16, rows: u16 },
    UnsortedOrOverlappingLinkSpan { prev_row: u16, prev_end: u16, row: u16, start: u16 },
    LinkSpanOnCleanRow(u16),
    TooManyStyles(usize),
    TooManyClusters(usize),
    TooManyUris(usize),
    TooManySpans(usize),
    SectionFlagMismatch(&'static str),
}

impl fmt::Display for CellsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { need, have } => write!(f, "CELLS payload truncated: need {need} B, have {have} B"),
            Self::TrailingBytes(n) => write!(f, "CELLS payload has {n} trailing bytes"),
            Self::UnsupportedFormatVer(v) => write!(f, "unsupported CELLS format_ver {v}"),
            Self::UnknownFlags(fl) => write!(f, "unknown CELLS flags {fl:#010x}"),
            Self::InvalidFlagCombination(msg) => write!(f, "invalid CELLS flag combination: {msg}"),
            Self::InvalidFrameId(id) => write!(f, "invalid CELLS frame_id {id}"),
            Self::InvalidDims { cols, rows } => write!(f, "invalid CELLS grid dimensions {cols}x{rows}"),
            Self::InvalidCursor { col, row, cols, rows, flags } => {
                write!(f, "invalid CELLS cursor ({col},{row}) flags={flags:#04x} for {cols}x{rows}")
            }
            Self::InvalidScroll { top, bottom, delta, rows } => {
                write!(f, "invalid CELLS scroll [{top},{bottom}) delta={delta} for rows={rows}")
            }
            Self::InvalidColorTag(t) => write!(f, "invalid CELLS ColorSpec tag {t}"),
            Self::InvalidOverrideColor(which) => {
                write!(f, "invalid CELLS {which} override color (must be Default or Rgb)")
            }
            Self::TooManyPaletteOverrides(n) => write!(f, "too many CELLS palette overrides: {n}"),
            Self::UnsortedPaletteOverride { prev, cur } => {
                write!(f, "CELLS palette overrides must be strictly ascending: {prev} then {cur}")
            }
            Self::InvalidAttrs(a) => write!(f, "invalid CELLS WireStyle attrs {a:#06x}"),
            Self::NonZeroReserved(field) => write!(f, "non-zero reserved field in CELLS: {field}"),
            Self::TooManyDirtyRows { count, rows } => write!(f, "CELLS dirty_row_count {count} > rows {rows}"),
            Self::DirtyRowCountMismatch { header, actual } => {
                write!(f, "CELLS dirty_row_count {header} != rows.len() {actual}")
            }
            Self::InvalidRowY { row_y, rows } => write!(f, "CELLS row_y {row_y} >= rows {rows}"),
            Self::UnsortedRowY { prev, cur } => write!(f, "CELLS row_y not strictly ascending: {prev} then {cur}"),
            Self::UnknownRowFlags(fl) => write!(f, "unknown CELLS row_flags {fl:#04x}"),
            Self::TooManyRowCells { count, cols } => write!(f, "CELLS row cell_count {count} > cols {cols}"),
            Self::InvalidCellScalar(cp) => {
                write!(f, "CELLS scalar {cp:#x} is not a valid non-control Unicode scalar")
            }
            Self::InvalidCellWidth(w) => write!(f, "invalid CELLS cell width {w}"),
            Self::InvalidWideTailContent(c) => write!(f, "CELLS wide tail cell has non-zero content {c:#x}"),
            Self::UnpairedWideCell { row_y, col, width } => {
                write!(f, "CELLS unpaired wide cell (width={width}) at row {row_y} col {col}")
            }
            Self::StyleIndexOutOfBounds { idx, count } => {
                write!(f, "CELLS style_idx {idx} out of bounds for style_count {count}")
            }
            Self::ClusterIndexOutOfBounds { idx, count } => {
                write!(f, "CELLS cluster_idx {idx} out of bounds for cluster_count {count}")
            }
            Self::UnreferencedCluster { idx, count } => {
                write!(f, "CELLS cluster entry {idx} (of {count}) is not referenced by any cell")
            }
            Self::InvalidClusterLen(n) => write!(f, "invalid CELLS cluster byte_len {n}"),
            Self::InvalidUtf8(where_) => write!(f, "invalid UTF-8 in CELLS {where_}"),
            Self::InvalidUriLen(n) => write!(f, "invalid CELLS hyperlink URI byte_len {n}"),
            Self::UriIndexOutOfBounds { idx, count } => {
                write!(f, "CELLS hyperlink uri_idx {idx} out of bounds for uri_count {count}")
            }
            Self::InvalidLinkSpan { row, start_col, end_col, cols, rows } => {
                write!(f, "invalid CELLS hyperlink span row={row} [{start_col},{end_col}) for {cols}x{rows}")
            }
            Self::UnsortedOrOverlappingLinkSpan { prev_row, prev_end, row, start } => {
                write!(f, "CELLS hyperlink spans unsorted/overlapping: ({prev_row},..{prev_end}) then ({row},{start})")
            }
            Self::LinkSpanOnCleanRow(row) => write!(f, "CELLS hyperlink span references non-dirty row {row}"),
            Self::TooManyStyles(n) => write!(f, "too many CELLS styles: {n}"),
            Self::TooManyClusters(n) => write!(f, "too many CELLS clusters: {n}"),
            Self::TooManyUris(n) => write!(f, "too many CELLS hyperlink URIs: {n}"),
            Self::TooManySpans(n) => write!(f, "too many CELLS hyperlink spans: {n}"),
            Self::SectionFlagMismatch(msg) => write!(f, "CELLS section/flag mismatch: {msg}"),
        }
    }
}

impl std::error::Error for CellsError {}

fn validate_header(h: &CellsHeader) -> Result<(), CellsError> {
    if h.format_ver != CELLS_FORMAT_VER {
        return Err(CellsError::UnsupportedFormatVer(h.format_ver));
    }
    if h.flags & !cells_flags::KNOWN_MASK != 0 {
        return Err(CellsError::UnknownFlags(h.flags));
    }
    let full = h.is_full();
    let view = h.is_view();
    let has_scroll = h.flags & cells_flags::HAS_SCROLL != 0;
    if view && !full {
        return Err(CellsError::InvalidFlagCombination("VIEW requires FULL"));
    }
    if has_scroll && full {
        return Err(CellsError::InvalidFlagCombination("HAS_SCROLL cannot be set with FULL"));
    }
    if h.frame_id == 0 || (full && h.frame_id != 1) {
        return Err(CellsError::InvalidFrameId(h.frame_id));
    }
    if h.cols == 0 || h.cols > CELLS_MAX_COLS || h.rows == 0 || h.rows > CELLS_MAX_ROWS {
        return Err(CellsError::InvalidDims { cols: h.cols, rows: h.rows });
    }
    if h.dirty_row_count > h.rows {
        return Err(CellsError::TooManyDirtyRows { count: h.dirty_row_count as usize, rows: h.rows });
    }
    if h.cursor_flags & cursor_flags::RESERVED_MASK != 0 {
        return Err(CellsError::NonZeroReserved("cursor_flags bit 7"));
    }
    if h.cursor_shape().is_none() {
        return Err(CellsError::InvalidCursor {
            col: h.cursor_col,
            row: h.cursor_row,
            cols: h.cols,
            rows: h.rows,
            flags: h.cursor_flags,
        });
    }
    if view {
        if h.cursor_visible() || h.cursor_col != 0 || h.cursor_row != 0 {
            return Err(CellsError::InvalidCursor {
                col: h.cursor_col,
                row: h.cursor_row,
                cols: h.cols,
                rows: h.rows,
                flags: h.cursor_flags,
            });
        }
    } else if h.cursor_col >= h.cols || h.cursor_row >= h.rows {
        return Err(CellsError::InvalidCursor {
            col: h.cursor_col,
            row: h.cursor_row,
            cols: h.cols,
            rows: h.rows,
            flags: h.cursor_flags,
        });
    }
    Ok(())
}

fn validate_scroll(s: ScrollShift, rows: u16) -> Result<(), CellsError> {
    if s.top >= s.bottom || s.bottom > rows || s.delta == 0 {
        return Err(CellsError::InvalidScroll { top: s.top, bottom: s.bottom, delta: s.delta, rows });
    }
    let span = s.bottom - s.top;
    if s.delta.unsigned_abs() >= span {
        return Err(CellsError::InvalidScroll { top: s.top, bottom: s.bottom, delta: s.delta, rows });
    }
    Ok(())
}

fn validate_override_color(c: ColorSpec, which: &'static str) -> Result<(), CellsError> {
    match c {
        ColorSpec::Default | ColorSpec::Rgb(_, _, _) => Ok(()),
        ColorSpec::Palette(_) => Err(CellsError::InvalidOverrideColor(which)),
    }
}

fn validate_attrs(attrs: u16) -> Result<(), CellsError> {
    if attrs & cell_attrs::RESERVED_MASK != 0 {
        return Err(CellsError::InvalidAttrs(attrs));
    }
    let ul = (attrs & cell_attrs::UNDERLINE_MASK) >> cell_attrs::UNDERLINE_SHIFT;
    if ul > cell_attrs::UNDERLINE_MAX {
        return Err(CellsError::InvalidAttrs(attrs));
    }
    Ok(())
}

fn validate_cell(cell: WireCell, style_count: usize, cluster_count: usize) -> Result<(), CellsError> {
    if cell.width > 2 {
        return Err(CellsError::InvalidCellWidth(cell.width));
    }
    if cell.width == 0 && cell.content != 0 {
        return Err(CellsError::InvalidWideTailContent(cell.content));
    }
    if usize::from(cell.style_idx) >= style_count {
        return Err(CellsError::StyleIndexOutOfBounds { idx: cell.style_idx, count: style_count });
    }
    if cell.content != 0 {
        if cell.content < CELLS_CLUSTER_BASE {
            let Some(ch) = char::from_u32(cell.content) else {
                return Err(CellsError::InvalidCellScalar(cell.content));
            };
            if ch.is_control() {
                return Err(CellsError::InvalidCellScalar(cell.content));
            }
        } else {
            let idx = cell.content - CELLS_CLUSTER_BASE;
            if idx as usize >= cluster_count {
                return Err(CellsError::ClusterIndexOutOfBounds { idx, count: cluster_count });
            }
        }
    }
    Ok(())
}

/// Verifies every cluster entry `0..cluster_count` is referenced by at least one cell in `rows`.
fn validate_all_clusters_referenced(rows: &[WireRow], cluster_count: usize) -> Result<(), CellsError> {
    if cluster_count == 0 {
        return Ok(());
    }
    let words = cluster_count.div_ceil(64);
    let mut used = vec![0u64; words];
    let mut distinct = 0usize;
    for row in rows {
        for cell in &row.cells {
            if cell.content >= CELLS_CLUSTER_BASE {
                let idx = (cell.content - CELLS_CLUSTER_BASE) as usize;
                let w = idx >> 6;
                let bit = 1u64 << (idx & 63);
                if used[w] & bit == 0 {
                    used[w] |= bit;
                    distinct += 1;
                }
            }
        }
    }
    if distinct == cluster_count {
        return Ok(());
    }
    for i in 0..cluster_count {
        if used[i >> 6] & (1u64 << (i & 63)) == 0 {
            return Err(CellsError::UnreferencedCluster { idx: i as u32, count: cluster_count });
        }
    }
    Ok(())
}

fn validate_frame(frame: &CellsFrame) -> Result<(), CellsError> {
    let h = &frame.header;
    validate_header(h)?;
    if usize::from(h.dirty_row_count) != frame.rows.len() {
        return Err(CellsError::DirtyRowCountMismatch { header: h.dirty_row_count, actual: frame.rows.len() });
    }
    if (h.flags & cells_flags::HAS_SCROLL != 0) != frame.scroll.is_some() {
        return Err(CellsError::SectionFlagMismatch("HAS_SCROLL vs scroll"));
    }
    if (h.flags & cells_flags::HAS_COLORS != 0) != frame.colors.is_some() {
        return Err(CellsError::SectionFlagMismatch("HAS_COLORS vs colors"));
    }
    if (h.flags & cells_flags::HAS_HYPERLINKS != 0) != frame.hyperlinks.is_some() {
        return Err(CellsError::SectionFlagMismatch("HAS_HYPERLINKS vs hyperlinks"));
    }
    if let Some(scroll) = frame.scroll {
        validate_scroll(scroll, h.rows)?;
    }
    if let Some(colors) = &frame.colors {
        validate_override_color(colors.fg, "fg")?;
        validate_override_color(colors.bg, "bg")?;
        validate_override_color(colors.cursor, "cursor")?;
        if colors.palette.len() > CELLS_MAX_PALETTE_ENTRIES {
            return Err(CellsError::TooManyPaletteOverrides(colors.palette.len()));
        }
        let mut prev: Option<u8> = None;
        for entry in &colors.palette {
            if let Some(p) = prev
                && entry.idx <= p
            {
                return Err(CellsError::UnsortedPaletteOverride { prev: p, cur: entry.idx });
            }
            prev = Some(entry.idx);
        }
    }
    if frame.styles.len() > usize::from(u16::MAX) {
        return Err(CellsError::TooManyStyles(frame.styles.len()));
    }
    for st in &frame.styles {
        validate_attrs(st.attrs)?;
    }
    if frame.clusters.len() > u32::MAX as usize {
        return Err(CellsError::TooManyClusters(frame.clusters.len()));
    }
    for c in &frame.clusters {
        if c.is_empty() || c.len() > CELLS_MAX_CLUSTER_BYTES {
            return Err(CellsError::InvalidClusterLen(c.len()));
        }
        if let Some(ch) = c.chars().find(|ch| ch.is_control()) {
            return Err(CellsError::InvalidCellScalar(ch as u32));
        }
    }
    let mut prev_y: Option<u16> = None;
    let mut cluster_ref_cells = 0usize;
    for row in &frame.rows {
        if row.row_y >= h.rows {
            return Err(CellsError::InvalidRowY { row_y: row.row_y, rows: h.rows });
        }
        if let Some(py) = prev_y
            && row.row_y <= py
        {
            return Err(CellsError::UnsortedRowY { prev: py, cur: row.row_y });
        }
        prev_y = Some(row.row_y);
        if row.flags & !row_flags::KNOWN_MASK != 0 {
            return Err(CellsError::UnknownRowFlags(row.flags));
        }
        if row.cells.len() > usize::from(h.cols) {
            return Err(CellsError::TooManyRowCells { count: row.cells.len(), cols: h.cols });
        }
        let mut expect_wide_tail = false;
        for (col, &cell) in row.cells.iter().enumerate() {
            validate_cell(cell, frame.styles.len(), frame.clusters.len())?;
            if expect_wide_tail {
                if cell.width != 0 {
                    return Err(CellsError::UnpairedWideCell { row_y: row.row_y, col: col as u16, width: cell.width });
                }
                expect_wide_tail = false;
            } else if cell.width == 0 {
                return Err(CellsError::UnpairedWideCell { row_y: row.row_y, col: col as u16, width: 0 });
            } else if cell.width == 2 {
                expect_wide_tail = true;
            }
            if cell.content >= CELLS_CLUSTER_BASE {
                cluster_ref_cells += 1;
            }
        }
        if expect_wide_tail {
            return Err(CellsError::UnpairedWideCell { row_y: row.row_y, col: (row.cells.len() - 1) as u16, width: 2 });
        }
    }
    if frame.clusters.len() > cluster_ref_cells {
        return Err(CellsError::UnreferencedCluster { idx: cluster_ref_cells as u32, count: frame.clusters.len() });
    }
    validate_all_clusters_referenced(&frame.rows, frame.clusters.len())?;
    if let Some(links) = &frame.hyperlinks {
        if links.uris.len() > usize::from(u16::MAX) {
            return Err(CellsError::TooManyUris(links.uris.len()));
        }
        for uri in &links.uris {
            if uri.is_empty() || uri.len() > CELLS_MAX_URI_BYTES {
                return Err(CellsError::InvalidUriLen(uri.len()));
            }
        }
        if links.spans.len() > u32::MAX as usize {
            return Err(CellsError::TooManySpans(links.spans.len()));
        }
        let mut prev_span: Option<WireLinkSpan> = None;
        for &span in &links.spans {
            if span.row >= h.rows || span.start_col >= span.end_col || span.end_col > h.cols {
                return Err(CellsError::InvalidLinkSpan {
                    row: span.row,
                    start_col: span.start_col,
                    end_col: span.end_col,
                    cols: h.cols,
                    rows: h.rows,
                });
            }
            if usize::from(span.uri_idx) >= links.uris.len() {
                return Err(CellsError::UriIndexOutOfBounds { idx: span.uri_idx, count: links.uris.len() });
            }
            if let Some(prev) = prev_span
                && (span.row < prev.row || (span.row == prev.row && span.start_col < prev.end_col))
            {
                return Err(CellsError::UnsortedOrOverlappingLinkSpan {
                    prev_row: prev.row,
                    prev_end: prev.end_col,
                    row: span.row,
                    start: span.start_col,
                });
            }
            prev_span = Some(span);
            if frame.rows.binary_search_by_key(&span.row, |r| r.row_y).is_err() {
                return Err(CellsError::LinkSpanOnCleanRow(span.row));
            }
        }
    }
    Ok(())
}

/// Encodes the per-subscriber head of a `CELLS` frame: the 12-byte wire frame header
/// followed by `seq: u64` and `frame_id: u64` (28 bytes total), for a shared body produced
/// by [`encode_cells_body`] of length `body_len`.
pub fn cells_head(stream: u32, seq: u64, frame_id: u64, body_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + CELLS_PREFIX_LEN);
    put_header(&mut out, ty::CELLS, stream, CELLS_PREFIX_LEN + body_len);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&frame_id.to_le_bytes());
    out
}

/// Encodes the subscriber-independent body of a `CELLS` payload (offset 16 onward:
/// `cols` through the end of the optional hyperlink section). Pair with [`cells_head`]
/// to broadcast one encoded body zero-copy to multiple `mode: "cells"` subscribers.
pub fn encode_cells_body(frame: &CellsFrame) -> Result<Vec<u8>, CellsError> {
    validate_frame(frame)?;
    let mut out = Vec::with_capacity(estimate_body_len(frame));
    write_cells_body(frame, &mut out);
    Ok(out)
}

/// Encodes a complete `CELLS` payload (starting at `seq`, without the 12-byte frame header).
pub fn encode_cells_payload(frame: &CellsFrame) -> Result<Vec<u8>, CellsError> {
    validate_frame(frame)?;
    let mut out = Vec::with_capacity(CELLS_PREFIX_LEN + estimate_body_len(frame));
    out.extend_from_slice(&frame.header.seq.to_le_bytes());
    out.extend_from_slice(&frame.header.frame_id.to_le_bytes());
    write_cells_body(frame, &mut out);
    Ok(out)
}

/// Encodes one whole `CELLS` (`0x86`) wire frame including its 12-byte frame header.
pub fn encode_cells(stream: u32, frame: &CellsFrame) -> Result<Vec<u8>, CellsError> {
    validate_frame(frame)?;
    let body_len = estimate_body_len(frame);
    let mut out = Vec::with_capacity(HEADER_LEN + CELLS_PREFIX_LEN + body_len);
    put_header(&mut out, ty::CELLS, stream, CELLS_PREFIX_LEN + body_len);
    out.extend_from_slice(&frame.header.seq.to_le_bytes());
    out.extend_from_slice(&frame.header.frame_id.to_le_bytes());
    write_cells_body(frame, &mut out);
    debug_assert_eq!(out.len(), HEADER_LEN + CELLS_PREFIX_LEN + body_len);
    Ok(out)
}

fn estimate_body_len(frame: &CellsFrame) -> usize {
    let mut n = CELLS_HEADER_LEN - CELLS_PREFIX_LEN; // 16 bytes
    if frame.scroll.is_some() {
        n += 8;
    }
    if let Some(c) = &frame.colors {
        n += 16 + c.palette.len() * 4;
    }
    n += 4 + frame.styles.len() * WireStyle::WIRE_LEN;
    for r in &frame.rows {
        n += 8 + r.cells.len() * WireCell::WIRE_LEN;
    }
    n += 4;
    for c in &frame.clusters {
        n += 2 + c.len();
    }
    if let Some(l) = &frame.hyperlinks {
        n += 2;
        for u in &l.uris {
            n += 2 + u.len();
        }
        n += 4 + l.spans.len() * 8;
    }
    n
}

fn write_cells_body(frame: &CellsFrame, out: &mut Vec<u8>) {
    let h = &frame.header;
    out.extend_from_slice(&h.cols.to_le_bytes());
    out.extend_from_slice(&h.rows.to_le_bytes());
    out.extend_from_slice(&h.flags.to_le_bytes());
    out.extend_from_slice(&h.cursor_col.to_le_bytes());
    out.extend_from_slice(&h.cursor_row.to_le_bytes());
    out.push(h.cursor_flags);
    out.push(h.format_ver);
    out.extend_from_slice(&h.dirty_row_count.to_le_bytes());

    if let Some(s) = frame.scroll {
        out.extend_from_slice(&s.top.to_le_bytes());
        out.extend_from_slice(&s.bottom.to_le_bytes());
        out.extend_from_slice(&s.delta.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
    }

    if let Some(c) = &frame.colors {
        out.extend_from_slice(&c.fg.to_bytes());
        out.extend_from_slice(&c.bg.to_bytes());
        out.extend_from_slice(&c.cursor.to_bytes());
        out.extend_from_slice(&(c.palette.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for p in &c.palette {
            out.extend_from_slice(&[p.idx, p.r, p.g, p.b]);
        }
    }

    out.extend_from_slice(&(frame.styles.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    for st in &frame.styles {
        out.extend_from_slice(&st.fg.to_bytes());
        out.extend_from_slice(&st.bg.to_bytes());
        out.extend_from_slice(&st.ul.to_bytes());
        out.extend_from_slice(&st.attrs.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
    }

    for row in &frame.rows {
        out.extend_from_slice(&row.row_y.to_le_bytes());
        out.push(row.flags);
        out.push(0);
        out.extend_from_slice(&(row.cells.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        for cell in &row.cells {
            out.extend_from_slice(&cell.content.to_le_bytes());
            out.extend_from_slice(&cell.style_idx.to_le_bytes());
            out.push(cell.width);
            out.push(0);
        }
    }

    out.extend_from_slice(&(frame.clusters.len() as u32).to_le_bytes());
    for c in &frame.clusters {
        out.extend_from_slice(&(c.len() as u16).to_le_bytes());
        out.extend_from_slice(c.as_bytes());
    }

    if let Some(links) = &frame.hyperlinks {
        out.extend_from_slice(&(links.uris.len() as u16).to_le_bytes());
        for u in &links.uris {
            out.extend_from_slice(&(u.len() as u16).to_le_bytes());
            out.extend_from_slice(u.as_bytes());
        }
        out.extend_from_slice(&(links.spans.len() as u32).to_le_bytes());
        for sp in &links.spans {
            out.extend_from_slice(&sp.row.to_le_bytes());
            out.extend_from_slice(&sp.start_col.to_le_bytes());
            out.extend_from_slice(&sp.end_col.to_le_bytes());
            out.extend_from_slice(&sp.uri_idx.to_le_bytes());
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], CellsError> {
        let end = self.pos.checked_add(n).ok_or(CellsError::Truncated { need: n, have: self.remaining() })?;
        if end > self.buf.len() {
            return Err(CellsError::Truncated { need: n, have: self.remaining() });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn take_u8(&mut self) -> Result<u8, CellsError> {
        Ok(self.take(1)?[0])
    }

    fn take_u16(&mut self) -> Result<u16, CellsError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn take_i16(&mut self) -> Result<i16, CellsError> {
        let s = self.take(2)?;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }

    fn take_u32(&mut self) -> Result<u32, CellsError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn take_u64(&mut self) -> Result<u64, CellsError> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }

    fn take_color(&mut self) -> Result<ColorSpec, CellsError> {
        let s = self.take(4)?;
        ColorSpec::from_bytes([s[0], s[1], s[2], s[3]])
    }
}

/// Reads `CellsHeader::flags` directly from a raw `CELLS` payload (bytes after the 12-byte
/// frame header) without decoding the frame.
///
/// Returns `None` if `payload` is too short to hold the 4-byte flags field (`< 24` bytes).
/// Does not validate the remainder of the frame; callers routing undecoded frames must still
/// let [`decode_cells`] judge validity.
pub fn peek_flags(payload: &[u8]) -> Option<u32> {
    let bytes: [u8; 4] = payload.get(CELLS_FLAGS_OFFSET..CELLS_FLAGS_OFFSET + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Reports whether a raw `CELLS` payload carries [`cells_flags::FULL`], read from its header
/// without decoding the frame. Returns `false` for payloads shorter than 24 bytes.
pub fn payload_is_full(payload: &[u8]) -> bool {
    peek_flags(payload).is_some_and(|flags| flags & cells_flags::FULL != 0)
}

/// Reports whether a raw `CELLS` payload carries [`cells_flags::VIEW`] (scrollback slice), read
/// from its header without decoding the frame. Returns `false` for payloads shorter than 24 bytes.
pub fn payload_is_view(payload: &[u8]) -> bool {
    peek_flags(payload).is_some_and(|flags| flags & cells_flags::VIEW != 0)
}

/// Decodes and strictly validates a `CELLS` (`0x86`) payload (bytes after the 12-byte frame header).
///
/// Guarantees zero panics and bounded allocations (every count is checked against remaining
/// payload bytes before reserving memory) on arbitrary untrusted input.
pub fn decode_cells(payload: &[u8]) -> Result<CellsFrame, CellsError> {
    let mut r = Reader::new(payload);
    if r.remaining() < CELLS_HEADER_LEN {
        return Err(CellsError::Truncated { need: CELLS_HEADER_LEN, have: r.remaining() });
    }
    let header = CellsHeader {
        seq: r.take_u64()?,
        frame_id: r.take_u64()?,
        cols: r.take_u16()?,
        rows: r.take_u16()?,
        flags: r.take_u32()?,
        cursor_col: r.take_u16()?,
        cursor_row: r.take_u16()?,
        cursor_flags: r.take_u8()?,
        format_ver: r.take_u8()?,
        dirty_row_count: r.take_u16()?,
    };
    validate_header(&header)?;

    let scroll = if header.flags & cells_flags::HAS_SCROLL != 0 {
        let top = r.take_u16()?;
        let bottom = r.take_u16()?;
        let delta = r.take_i16()?;
        let reserved = r.take_u16()?;
        if reserved != 0 {
            return Err(CellsError::NonZeroReserved("ScrollShift::reserved"));
        }
        let s = ScrollShift { top, bottom, delta };
        validate_scroll(s, header.rows)?;
        Some(s)
    } else {
        None
    };

    let colors = if header.flags & cells_flags::HAS_COLORS != 0 {
        let fg = r.take_color()?;
        validate_override_color(fg, "fg")?;
        let bg = r.take_color()?;
        validate_override_color(bg, "bg")?;
        let cursor = r.take_color()?;
        validate_override_color(cursor, "cursor")?;
        let palette_count = usize::from(r.take_u16()?);
        let pad = r.take_u16()?;
        if pad != 0 {
            return Err(CellsError::NonZeroReserved("ColorOverrides::_pad"));
        }
        if palette_count > CELLS_MAX_PALETTE_ENTRIES {
            return Err(CellsError::TooManyPaletteOverrides(palette_count));
        }
        let need = palette_count * 4;
        if r.remaining() < need {
            return Err(CellsError::Truncated { need, have: r.remaining() });
        }
        let mut palette = Vec::with_capacity(palette_count);
        let mut prev_idx: Option<u8> = None;
        for _ in 0..palette_count {
            let e = r.take(4)?;
            let idx = e[0];
            if let Some(p) = prev_idx
                && idx <= p
            {
                return Err(CellsError::UnsortedPaletteOverride { prev: p, cur: idx });
            }
            prev_idx = Some(idx);
            palette.push(PaletteOverride { idx, r: e[1], g: e[2], b: e[3] });
        }
        Some(ColorOverrides { fg, bg, cursor, palette })
    } else {
        None
    };

    let style_count = usize::from(r.take_u16()?);
    let style_pad = r.take_u16()?;
    if style_pad != 0 {
        return Err(CellsError::NonZeroReserved("StyleTable::_pad"));
    }
    let styles_bytes = style_count * WireStyle::WIRE_LEN;
    if r.remaining() < styles_bytes {
        return Err(CellsError::Truncated { need: styles_bytes, have: r.remaining() });
    }
    let mut styles = Vec::with_capacity(style_count);
    for _ in 0..style_count {
        let fg = r.take_color()?;
        let bg = r.take_color()?;
        let ul = r.take_color()?;
        let attrs = r.take_u16()?;
        let pad = r.take_u16()?;
        if pad != 0 {
            return Err(CellsError::NonZeroReserved("WireStyle::_pad"));
        }
        validate_attrs(attrs)?;
        styles.push(WireStyle { fg, bg, ul, attrs });
    }

    let dirty_rows_n = usize::from(header.dirty_row_count);
    let min_rows_bytes = dirty_rows_n * 8;
    if r.remaining() < min_rows_bytes {
        return Err(CellsError::Truncated { need: min_rows_bytes, have: r.remaining() });
    }
    let mut rows = Vec::with_capacity(dirty_rows_n);
    let mut prev_y: Option<u16> = None;
    let mut max_cluster_ref: Option<u32> = None;
    let mut cluster_ref_cells = 0usize;
    for _ in 0..dirty_rows_n {
        let row_y = r.take_u16()?;
        let flags = r.take_u8()?;
        let pad = r.take_u8()?;
        let cell_count = usize::from(r.take_u16()?);
        let pad2 = r.take_u16()?;
        if row_y >= header.rows {
            return Err(CellsError::InvalidRowY { row_y, rows: header.rows });
        }
        if let Some(py) = prev_y
            && row_y <= py
        {
            return Err(CellsError::UnsortedRowY { prev: py, cur: row_y });
        }
        prev_y = Some(row_y);
        if flags & !row_flags::KNOWN_MASK != 0 {
            return Err(CellsError::UnknownRowFlags(flags));
        }
        if pad != 0 {
            return Err(CellsError::NonZeroReserved("RowRecord::_pad"));
        }
        if pad2 != 0 {
            return Err(CellsError::NonZeroReserved("RowRecord::_pad2"));
        }
        if cell_count > usize::from(header.cols) {
            return Err(CellsError::TooManyRowCells { count: cell_count, cols: header.cols });
        }
        let cells_bytes = cell_count * WireCell::WIRE_LEN;
        if r.remaining() < cells_bytes {
            return Err(CellsError::Truncated { need: cells_bytes, have: r.remaining() });
        }
        let mut cells = Vec::with_capacity(cell_count);
        let mut expect_wide_tail = false;
        for col in 0..cell_count {
            let content = r.take_u32()?;
            let style_idx = r.take_u16()?;
            let width = r.take_u8()?;
            let cpad = r.take_u8()?;
            if cpad != 0 {
                return Err(CellsError::NonZeroReserved("WireCell::_pad"));
            }
            if width > 2 {
                return Err(CellsError::InvalidCellWidth(width));
            }
            if width == 0 && content != 0 {
                return Err(CellsError::InvalidWideTailContent(content));
            }
            if expect_wide_tail {
                if width != 0 {
                    return Err(CellsError::UnpairedWideCell { row_y, col: col as u16, width });
                }
                expect_wide_tail = false;
            } else if width == 0 {
                return Err(CellsError::UnpairedWideCell { row_y, col: col as u16, width: 0 });
            } else if width == 2 {
                expect_wide_tail = true;
            }
            if usize::from(style_idx) >= style_count {
                return Err(CellsError::StyleIndexOutOfBounds { idx: style_idx, count: style_count });
            }
            if content != 0 {
                if content < CELLS_CLUSTER_BASE {
                    let Some(ch) = char::from_u32(content) else {
                        return Err(CellsError::InvalidCellScalar(content));
                    };
                    if ch.is_control() {
                        return Err(CellsError::InvalidCellScalar(content));
                    }
                } else {
                    let cidx = content - CELLS_CLUSTER_BASE;
                    max_cluster_ref = Some(max_cluster_ref.map_or(cidx, |m| m.max(cidx)));
                    cluster_ref_cells += 1;
                }
            }
            cells.push(WireCell { content, style_idx, width });
        }
        if expect_wide_tail {
            return Err(CellsError::UnpairedWideCell { row_y, col: (cell_count - 1) as u16, width: 2 });
        }
        rows.push(WireRow { row_y, flags, cells });
    }

    let cluster_count_u32 = r.take_u32()?;
    let cluster_count = usize::try_from(cluster_count_u32).map_err(|_| CellsError::TooManyClusters(usize::MAX))?;
    // Each cluster takes at least 3 bytes (2-byte len >= 1 + at least 1 UTF-8 byte).
    let min_cluster_bytes =
        cluster_count.checked_mul(3).ok_or(CellsError::Truncated { need: usize::MAX, have: r.remaining() })?;
    if r.remaining() < min_cluster_bytes {
        return Err(CellsError::Truncated { need: min_cluster_bytes, have: r.remaining() });
    }
    // Reject unreferenced clusters before allocating the cluster table (closes allocation amplification).
    if cluster_count > cluster_ref_cells {
        return Err(CellsError::UnreferencedCluster { idx: cluster_ref_cells as u32, count: cluster_count });
    }
    if let Some(max_cidx) = max_cluster_ref
        && max_cidx as usize >= cluster_count
    {
        return Err(CellsError::ClusterIndexOutOfBounds { idx: max_cidx, count: cluster_count });
    }
    validate_all_clusters_referenced(&rows, cluster_count)?;
    let mut clusters = Vec::with_capacity(cluster_count);
    for _ in 0..cluster_count {
        let len = usize::from(r.take_u16()?);
        if len == 0 || len > CELLS_MAX_CLUSTER_BYTES {
            return Err(CellsError::InvalidClusterLen(len));
        }
        let bytes = r.take(len)?;
        let s = std::str::from_utf8(bytes).map_err(|_| CellsError::InvalidUtf8("cluster"))?;
        if let Some(ch) = s.chars().find(|ch| ch.is_control()) {
            return Err(CellsError::InvalidCellScalar(ch as u32));
        }
        clusters.push(s.to_owned());
    }

    let hyperlinks = if header.flags & cells_flags::HAS_HYPERLINKS != 0 {
        let uri_count = usize::from(r.take_u16()?);
        let min_uri_bytes = uri_count * 3;
        if r.remaining() < min_uri_bytes {
            return Err(CellsError::Truncated { need: min_uri_bytes, have: r.remaining() });
        }
        let mut uris = Vec::with_capacity(uri_count);
        for _ in 0..uri_count {
            let len = usize::from(r.take_u16()?);
            if len == 0 || len > CELLS_MAX_URI_BYTES {
                return Err(CellsError::InvalidUriLen(len));
            }
            let bytes = r.take(len)?;
            let s = std::str::from_utf8(bytes).map_err(|_| CellsError::InvalidUtf8("hyperlink URI"))?;
            uris.push(s.to_owned());
        }
        let span_count_u32 = r.take_u32()?;
        let span_count = usize::try_from(span_count_u32).map_err(|_| CellsError::TooManySpans(usize::MAX))?;
        let spans_bytes =
            span_count.checked_mul(8).ok_or(CellsError::Truncated { need: usize::MAX, have: r.remaining() })?;
        if r.remaining() < spans_bytes {
            return Err(CellsError::Truncated { need: spans_bytes, have: r.remaining() });
        }
        let mut spans = Vec::with_capacity(span_count);
        let mut prev_span: Option<WireLinkSpan> = None;
        for _ in 0..span_count {
            let row = r.take_u16()?;
            let start_col = r.take_u16()?;
            let end_col = r.take_u16()?;
            let uri_idx = r.take_u16()?;
            if row >= header.rows || start_col >= end_col || end_col > header.cols {
                return Err(CellsError::InvalidLinkSpan {
                    row,
                    start_col,
                    end_col,
                    cols: header.cols,
                    rows: header.rows,
                });
            }
            if usize::from(uri_idx) >= uris.len() {
                return Err(CellsError::UriIndexOutOfBounds { idx: uri_idx, count: uris.len() });
            }
            if let Some(prev) = prev_span
                && (row < prev.row || (row == prev.row && start_col < prev.end_col))
            {
                return Err(CellsError::UnsortedOrOverlappingLinkSpan {
                    prev_row: prev.row,
                    prev_end: prev.end_col,
                    row,
                    start: start_col,
                });
            }
            let span = WireLinkSpan { row, start_col, end_col, uri_idx };
            prev_span = Some(span);
            if rows.binary_search_by_key(&row, |rw| rw.row_y).is_err() {
                return Err(CellsError::LinkSpanOnCleanRow(row));
            }
            spans.push(span);
        }
        Some(WireHyperlinks { uris, spans })
    } else {
        None
    };

    if r.remaining() != 0 {
        return Err(CellsError::TrailingBytes(r.remaining()));
    }

    Ok(CellsFrame { header, scroll, colors, styles, rows, clusters, hyperlinks })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_full_frame() -> CellsFrame {
        CellsFrame {
            header: CellsHeader {
                seq: 2,
                frame_id: 1,
                cols: 80,
                rows: 24,
                flags: cells_flags::FULL,
                cursor_col: 2,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(true, false, false, WireCursorShape::Block, false),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: vec![
                    WireCell { content: '$' as u32, style_idx: 0, width: 1 },
                    WireCell { content: ' ' as u32, style_idx: 0, width: 1 },
                ],
            }],
            clusters: vec![],
            hyperlinks: None,
        }
    }

    fn sample_all_sections_delta() -> CellsFrame {
        CellsFrame {
            header: CellsHeader {
                seq: 1234,
                frame_id: 7,
                cols: 80,
                rows: 24,
                flags: cells_flags::HAS_SCROLL
                    | cells_flags::HAS_COLORS
                    | cells_flags::HAS_HYPERLINKS
                    | cells_flags::SYNC_ACTIVE
                    | cells_flags::REVERSE_VIDEO,
                cursor_col: 5,
                cursor_row: 23,
                cursor_flags: CellsHeader::pack_cursor_flags(true, true, true, WireCursorShape::Bar, true),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 2,
            },
            scroll: Some(ScrollShift { top: 0, bottom: 24, delta: -1 }),
            colors: Some(ColorOverrides {
                fg: ColorSpec::Rgb(0xee, 0xee, 0xee),
                bg: ColorSpec::Default,
                cursor: ColorSpec::Rgb(0x11, 0x22, 0x33),
                palette: vec![
                    PaletteOverride { idx: 1, r: 255, g: 0, b: 0 },
                    PaletteOverride { idx: 15, r: 250, g: 250, b: 250 },
                ],
            }),
            styles: vec![
                WireStyle::DEFAULT,
                WireStyle {
                    fg: ColorSpec::Palette(1),
                    bg: ColorSpec::Rgb(10, 20, 30),
                    ul: ColorSpec::Palette(4),
                    attrs: cell_attrs::BOLD
                        | cell_attrs::ITALIC
                        | (cell_attrs::UNDERLINE_CURLY << cell_attrs::UNDERLINE_SHIFT)
                        | cell_attrs::UNDERLINE_COLOR,
                },
            ],
            rows: vec![
                WireRow {
                    row_y: 22,
                    flags: row_flags::SOFT_WRAPPED,
                    cells: vec![
                        WireCell { content: CELLS_CLUSTER_BASE, style_idx: 1, width: 2 },
                        WireCell { content: 0, style_idx: 1, width: 0 },
                    ],
                },
                WireRow { row_y: 23, flags: 0, cells: vec![WireCell { content: 'A' as u32, style_idx: 0, width: 1 }] },
            ],
            clusters: vec!["👨‍👩‍👧‍👦".into()],
            hyperlinks: Some(WireHyperlinks {
                uris: vec!["https://example.org/docs".into()],
                spans: vec![WireLinkSpan { row: 22, start_col: 0, end_col: 2, uri_idx: 0 }],
            }),
        }
    }

    #[test]
    fn round_trip_full_and_delta_with_all_sections() {
        let full = sample_full_frame();
        let bytes = encode_cells_payload(&full).unwrap();
        assert_eq!(decode_cells(&bytes).unwrap(), full);

        let delta = sample_all_sections_delta();
        let payload = encode_cells_payload(&delta).unwrap();
        assert_eq!(decode_cells(&payload).unwrap(), delta);

        // Verify split cells_head + encode_cells_body matches encode_cells byte-for-byte.
        let body = encode_cells_body(&delta).unwrap();
        let mut combined = cells_head(7, delta.header.seq, delta.header.frame_id, body.len());
        combined.extend_from_slice(&body);
        assert_eq!(combined, encode_cells(7, &delta).unwrap());
    }

    #[test]
    fn peek_flags_and_payload_predicates_match_decode_cells_and_handle_truncation() {
        let full = sample_full_frame();
        let full_payload = encode_cells_payload(&full).unwrap();
        let full_framed = encode_cells(7, &full).unwrap();
        assert_eq!(&full_framed[HEADER_LEN..], full_payload.as_slice());
        assert_eq!(peek_flags(&full_payload), Some(decode_cells(&full_payload).unwrap().header.flags));
        assert!(payload_is_full(&full_payload));
        assert!(!payload_is_view(&full_payload));

        let mut view = sample_full_frame();
        view.header.flags = cells_flags::FULL | cells_flags::VIEW;
        view.header.cursor_col = 0;
        view.header.cursor_row = 0;
        view.header.cursor_flags = CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
        let view_payload = encode_cells_payload(&view).unwrap();
        let view_framed = encode_cells(7, &view).unwrap();
        assert_eq!(&view_framed[HEADER_LEN..], view_payload.as_slice());
        assert_eq!(peek_flags(&view_payload), Some(decode_cells(&view_payload).unwrap().header.flags));
        assert!(payload_is_full(&view_payload));
        assert!(payload_is_view(&view_payload));

        let mut delta = sample_all_sections_delta();
        delta.header.flags |= cells_flags::USES_SYNC;
        let delta_payload = encode_cells_payload(&delta).unwrap();
        assert_eq!(peek_flags(&delta_payload), Some(decode_cells(&delta_payload).unwrap().header.flags));
        assert!(!payload_is_full(&delta_payload));
        assert!(!payload_is_view(&delta_payload));

        // Payloads shorter than CELLS_FLAGS_OFFSET + 4 (24 bytes) return None / false without panicking.
        for len in 0..CELLS_FLAGS_OFFSET + 4 {
            assert_eq!(peek_flags(&view_payload[..len]), None, "len={len}");
            assert!(!payload_is_full(&view_payload[..len]), "len={len}");
            assert!(!payload_is_view(&view_payload[..len]), "len={len}");
        }
        assert_eq!(peek_flags(&view_payload[..CELLS_FLAGS_OFFSET + 4]), Some(cells_flags::FULL | cells_flags::VIEW));
        assert!(payload_is_full(&view_payload[..CELLS_FLAGS_OFFSET + 4]));
        assert!(payload_is_view(&view_payload[..CELLS_FLAGS_OFFSET + 4]));
    }

    #[test]
    fn rejects_adversarial_mutations_and_truncations() {
        let mut valid = encode_cells_payload(&sample_full_frame()).unwrap();
        // Every strict prefix must return Truncated (never panic).
        for len in 0..valid.len() {
            assert!(matches!(decode_cells(&valid[..len]), Err(CellsError::Truncated { .. })), "len={len}");
        }
        // Every strict prefix of the all-sections delta also returns Truncated.
        let valid_delta = encode_cells_payload(&sample_all_sections_delta()).unwrap();
        for len in 0..valid_delta.len() {
            assert!(matches!(decode_cells(&valid_delta[..len]), Err(CellsError::Truncated { .. })), "delta len={len}");
        }
        // Trailing byte rejected.
        valid.push(0);
        assert_eq!(decode_cells(&valid), Err(CellsError::TrailingBytes(1)));
        valid.pop();

        // Unknown format_ver.
        let mut bad = valid.clone();
        bad[29] = 2;
        assert_eq!(decode_cells(&bad), Err(CellsError::UnsupportedFormatVer(2)));

        // Unknown flag bit.
        let mut bad = valid.clone();
        bad[20..24].copy_from_slice(&(cells_flags::FULL | (1 << 15)).to_le_bytes());
        assert!(matches!(decode_cells(&bad), Err(CellsError::UnknownFlags(_))));

        // VIEW without FULL.
        let mut bad = valid.clone();
        bad[20..24].copy_from_slice(&cells_flags::VIEW.to_le_bytes());
        assert!(matches!(decode_cells(&bad), Err(CellsError::InvalidFlagCombination(_))));

        // HAS_SCROLL with FULL.
        let mut bad = valid.clone();
        bad[20..24].copy_from_slice(&(cells_flags::FULL | cells_flags::HAS_SCROLL).to_le_bytes());
        assert!(matches!(decode_cells(&bad), Err(CellsError::InvalidFlagCombination(_))));

        // FULL with frame_id != 1.
        let mut bad = valid.clone();
        bad[8..16].copy_from_slice(&2u64.to_le_bytes());
        assert_eq!(decode_cells(&bad), Err(CellsError::InvalidFrameId(2)));

        // Surrogate and C0/DEL/C1 control scalars in cell content and clusters rejected.
        for bad_cp in [0xD800u32, 0x07, 0x1B, 0x7F, 0x80, 0x9B] {
            let mut f = sample_full_frame();
            f.rows[0].cells[0].content = bad_cp;
            assert_eq!(encode_cells_payload(&f), Err(CellsError::InvalidCellScalar(bad_cp)));
        }
        for bad_cluster in ["a\x1bb", "a\0b", "a\x7fb", "a\u{0085}b"] {
            let mut f = sample_all_sections_delta();
            f.clusters[0] = bad_cluster.into();
            assert!(matches!(encode_cells_payload(&f), Err(CellsError::InvalidCellScalar(_))));
        }

        // Wide-cell pairing enforced on both encode and decode.
        let mut wide_at_end = sample_full_frame();
        wide_at_end.rows[0].cells[1].width = 2;
        assert!(matches!(
            encode_cells_payload(&wide_at_end),
            Err(CellsError::UnpairedWideCell { col: 1, width: 2, .. })
        ));
        let mut wide_before_narrow = sample_full_frame();
        wide_before_narrow.rows[0].cells[0].width = 2;
        assert!(matches!(
            encode_cells_payload(&wide_before_narrow),
            Err(CellsError::UnpairedWideCell { col: 1, width: 1, .. })
        ));
        let mut orphan_tail = sample_full_frame();
        orphan_tail.rows[0].cells[0] = WireCell { content: 0, style_idx: 0, width: 0 };
        assert!(matches!(
            encode_cells_payload(&orphan_tail),
            Err(CellsError::UnpairedWideCell { col: 0, width: 0, .. })
        ));

        // Huge bogus cluster_count must NOT OOM — rejected as Truncated before allocation.
        let mut huge_clusters = valid.clone();
        let cl_off = huge_clusters.len() - 4;
        huge_clusters[cl_off..cl_off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decode_cells(&huge_clusters), Err(CellsError::Truncated { .. })));

        // Unreferenced cluster amplification payload (0 dirty rows, 1000 1-byte clusters) rejected before allocation.
        let empty_full = CellsFrame {
            header: CellsHeader {
                seq: 1,
                frame_id: 1,
                cols: 80,
                rows: 24,
                flags: cells_flags::FULL,
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: 0,
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 0,
            },
            scroll: None,
            colors: None,
            styles: vec![],
            rows: vec![],
            clusters: vec![],
            hyperlinks: None,
        };
        let mut cluster_bomb = encode_cells_payload(&empty_full).unwrap();
        let off = cluster_bomb.len() - 4;
        cluster_bomb[off..off + 4].copy_from_slice(&1000u32.to_le_bytes());
        for _ in 0..1000 {
            cluster_bomb.extend_from_slice(&[1, 0, b'a']);
        }
        assert_eq!(decode_cells(&cluster_bomb), Err(CellsError::UnreferencedCluster { idx: 0, count: 1000 }));

        // Partially unreferenced cluster table (2 cells both referencing cluster 0, entry 1 unused) rejected.
        let mut unused_entry = sample_all_sections_delta();
        unused_entry.rows[1].cells[0].content = CELLS_CLUSTER_BASE; // both refs point to 0
        unused_entry.clusters.push("e\u{0301}".into()); // entry 1 unreferenced
        assert_eq!(encode_cells_payload(&unused_entry), Err(CellsError::UnreferencedCluster { idx: 1, count: 2 }));

        // Hidden cursor on a live frame preserves valid viewport position; out-of-bounds rejected.
        let mut hidden = sample_full_frame();
        hidden.header.cursor_flags = CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
        hidden.header.cursor_col = 13;
        hidden.header.cursor_row = 5;
        let hidden_bytes = encode_cells_payload(&hidden).unwrap();
        assert_eq!(decode_cells(&hidden_bytes).unwrap(), hidden);
        hidden.header.cursor_col = 80;
        assert!(matches!(encode_cells_payload(&hidden), Err(CellsError::InvalidCursor { .. })));

        // VIEW frames must have cursor hidden at (0, 0).
        let mut bad_view = sample_full_frame();
        bad_view.header.flags = cells_flags::FULL | cells_flags::VIEW;
        bad_view.header.cursor_flags =
            CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
        bad_view.header.cursor_col = 3;
        assert!(matches!(encode_cells_payload(&bad_view), Err(CellsError::InvalidCursor { .. })));
    }

    #[test]
    fn fuzz_decoder_never_panics_on_arbitrary_bytes() {
        // Deterministic xorshift64* corpus seeded from both FULL and all-sections DELTA frames
        // (scroll, colors, styles, wide cells, clusters, hyperlinks), plus count perturbations.
        let base_full = encode_cells_payload(&sample_full_frame()).unwrap();
        let base_delta = encode_cells_payload(&sample_all_sections_delta()).unwrap();
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };

        let mut buf = Vec::with_capacity(512);
        for i in 0..30_000 {
            buf.clear();
            let seed = if i & 1 == 0 { &base_delta } else { &base_full };
            match i % 6 {
                0 => {
                    // Mutate valid FULL or all-sections DELTA at 1..4 byte offsets.
                    buf.extend_from_slice(seed);
                    let flips = (next() % 4) + 1;
                    for _ in 0..flips {
                        let idx = (next() as usize) % buf.len();
                        buf[idx] ^= (next() as u8).max(1);
                    }
                }
                1 => {
                    // Targeted count perturbation inside valid frames (hits scroll/colors/styles/rows/clusters/links).
                    buf.extend_from_slice(seed);
                    let pos = (next() as usize) % buf.len().saturating_sub(3).max(1);
                    let extreme: &[u8] = match next() % 4 {
                        0 => &[0xff, 0xff],
                        1 => &[0x00, 0x00],
                        2 => &[0xff, 0xff, 0xff, 0xff],
                        _ => &[0x01, 0x00],
                    };
                    let n = extreme.len().min(buf.len() - pos);
                    buf[pos..pos + n].copy_from_slice(&extreme[..n]);
                }
                2 => {
                    // Random length 0..256 arbitrary bytes.
                    let len = (next() as usize) % 256;
                    for _ in 0..len {
                        buf.push(next() as u8);
                    }
                }
                3 => {
                    // Valid header prefix + random tail (tests every section parser & OOM guards).
                    buf.extend_from_slice(&seed[..CELLS_HEADER_LEN]);
                    let flags = (next() as u32) & cells_flags::KNOWN_MASK;
                    buf[20..24].copy_from_slice(&flags.to_le_bytes());
                    let tail = (next() as usize) % 192;
                    for _ in 0..tail {
                        buf.push(next() as u8);
                    }
                }
                4 => {
                    // Valid prefix up to a random section boundary + mutated tail.
                    let cut = CELLS_HEADER_LEN + ((next() as usize) % (seed.len() - CELLS_HEADER_LEN));
                    buf.extend_from_slice(&seed[..cut]);
                    let extra = (next() as usize) % 64;
                    for _ in 0..extra {
                        buf.push(next() as u8);
                    }
                }
                _ => {
                    // Truncated or extended valid frame.
                    let len = (next() as usize) % (seed.len() + 32);
                    for j in 0..len {
                        buf.push(seed.get(j).copied().unwrap_or_else(|| next() as u8));
                    }
                }
            }
            if let Ok(decoded) = decode_cells(&buf) {
                // Any accepted payload MUST round-trip identically!
                let reencoded = encode_cells_payload(&decoded).expect("decoded CELLS frame must re-encode");
                assert_eq!(reencoded, buf, "canonical round-trip mismatch on fuzz iter {i}");
            }
        }
    }
}
