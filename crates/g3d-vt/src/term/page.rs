//! Packed 8-byte cell and paged row storage (`S1`, `S3`, `S4`, `S5`, `S6`).
//!
//! Layout overview:
//! - [`Cell`] is exactly 8 bytes (`#[repr(C)]`, `Copy`):
//!   - `content: u32` uses the wire [`CLUSTER_BASE`] (`0x11_0000`) convention:
//!     `0` = blank / spacer / tail; `1..CLUSTER_BASE` = Unicode scalar (never a
//!     C0/C1 control char); `>= CLUSTER_BASE` = `CLUSTER_BASE + cluster_id` into
//!     the page-local UTF-8 [`PageClusterTable`].
//!   - `style_id: u16` indexes the page-local [`PageStyleTable`] (`0` =
//!     [`Style::default()`]). By engine invariant (`S4`), `WideTail` always
//!     carries its preceding `Wide` head's `style_id`.
//!   - `meta: u16` packs the 2-bit [`WideTag`] (`0=Narrow, 1=Wide, 2=WideTail,
//!     3=WideSpacerHead`), `HAS_HYPERLINK` (bit 2), and `PROTECTED` (bit 3).
//! - [`Page`] stores `cap_rows * cols` cells in a single flat `Box<[Cell]>` slab
//!   plus a `Box<[RowMeta]>` header array (16 B/row) with monotonic engine
//!   `row_id: u64`. Pages with no non-default styles, clusters, or hyperlinks
//!   allocate zero bytes in their side tables.
//! - [`RowView`] exposes one zero-allocation view over viewport and scrollback
//!   rows alike (`S6`).

use std::collections::HashMap;

use crate::term::style::Style;

/// `Cell::content` values at or above this index the page-local UTF-8 cluster
/// table (`content - CLUSTER_BASE`). Matches `g3d_wire::cells::CELLS_CLUSTER_BASE`.
pub const CLUSTER_BASE: u32 = 0x11_0000;

/// Hard cap on Unicode scalars per cell grapheme cluster (bounds combining floods).
pub const MAX_CLUSTER_CPS: usize = 32;

/// Hard cap on UTF-8 bytes per cell grapheme cluster (matches `CELLS_MAX_CLUSTER_BYTES`).
pub const MAX_CLUSTER_BYTES: usize = 1024;

/// Style table compaction threshold per page before reclaiming unreferenced style ids.
const STYLE_COMPACT_THRESHOLD: usize = 4096;

/// Cluster table compaction thresholds per page before reclaiming overwritten clusters.
const CLUSTER_COMPACT_SLOTS: usize = 2048;
const CLUSTER_COMPACT_BYTES: usize = 64 * 1024;

/// Linear scan threshold before switching [`PageStyleTable`] lookup to a hash map.
const STYLE_LINEAR_LIMIT: usize = 16;

/// Wide-character placement tag packed into [`Cell::meta`] bits `0..=1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum WideTag {
    #[default]
    Narrow = 0,
    Wide = 1,
    WideTail = 2,
    WideSpacerHead = 3,
}

impl WideTag {
    /// Display width (`1` narrow/spacer-head, `2` wide head, `0` wide tail),
    /// matching `WireCell::width`.
    #[inline]
    pub const fn display_width(self) -> u8 {
        const LUT: [u8; 4] = [1, 2, 0, 1];
        LUT[self as usize]
    }
}

/// Packed 8-byte terminal cell (`S1`, `S4`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Cell {
    /// `0` = blank / spacer / tail; `1..CLUSTER_BASE` = Unicode scalar (never C0/C1
    /// control); `>= CLUSTER_BASE` = `CLUSTER_BASE + page_cluster_id`.
    pub content: u32,
    /// Page-local style index (`0` = [`Style::default()`]).
    pub style_id: u16,
    /// Bits `0..=1`: [`WideTag`]; bit 2: `HAS_HYPERLINK`; bit 3: `PROTECTED`.
    pub meta: u16,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 8);

impl Cell {
    pub const WIDE_MASK: u16 = 0b11;
    pub const HAS_HYPERLINK: u16 = 1 << 2;
    pub const PROTECTED: u16 = 1 << 3;

    pub const DEFAULT: Cell = Cell { content: 0, style_id: 0, meta: 0 };

    /// Blank cell carrying `style_id` (no text, narrow, no hyperlink).
    #[inline]
    pub const fn blank(style_id: u16) -> Self {
        Self { content: 0, style_id, meta: 0 }
    }

    /// Single printable ASCII byte (`0x20..=0x7E`, narrow).
    #[inline]
    pub const fn ascii(byte: u8, style_id: u16, has_link: bool) -> Self {
        let meta = if has_link { Self::HAS_HYPERLINK } else { 0 };
        Self { content: byte as u32, style_id, meta }
    }

    /// Single Unicode scalar cell (`S4`: strips control codepoints to `0`).
    #[inline]
    pub const fn from_char(ch: char, style_id: u16, wide: WideTag, has_link: bool) -> Self {
        let content = sanitize_scalar_u32(ch as u32);
        let meta = (wide as u16) | if has_link { Self::HAS_HYPERLINK } else { 0 };
        Self { content, style_id, meta }
    }

    /// Multi-codepoint UTF-8 cluster cell referencing `cluster_id` in the page table.
    #[inline]
    pub const fn from_cluster(cluster_id: u32, style_id: u16, wide: WideTag, has_link: bool) -> Self {
        let meta = (wide as u16) | if has_link { Self::HAS_HYPERLINK } else { 0 };
        Self { content: CLUSTER_BASE + cluster_id, style_id, meta }
    }

    /// Second column of a width-2 character (`S4`: inherits head's `style_id` and link flag).
    #[inline]
    pub const fn wide_tail(style_id: u16, has_link: bool) -> Self {
        let meta = (WideTag::WideTail as u16) | if has_link { Self::HAS_HYPERLINK } else { 0 };
        Self { content: 0, style_id, meta }
    }

    /// Trailing spacer at `cols - 1` before a soft-wrapped wide character.
    #[inline]
    pub const fn spacer_head(style_id: u16, has_link: bool) -> Self {
        let meta = (WideTag::WideSpacerHead as u16) | if has_link { Self::HAS_HYPERLINK } else { 0 };
        Self { content: 0, style_id, meta }
    }

    #[inline]
    pub const fn wide_tag(self) -> WideTag {
        match self.meta & Self::WIDE_MASK {
            0 => WideTag::Narrow,
            1 => WideTag::Wide,
            2 => WideTag::WideTail,
            _ => WideTag::WideSpacerHead,
        }
    }

    /// Display width matching wire `WireCell::width`: `1` narrow/spacer-head, `2` wide, `0` tail.
    #[inline]
    pub const fn width(self) -> u8 {
        const LUT: [u8; 4] = [1, 2, 0, 1];
        LUT[(self.meta & Self::WIDE_MASK) as usize]
    }

    #[inline]
    pub const fn is_wide_head(self) -> bool {
        (self.meta & Self::WIDE_MASK) == WideTag::Wide as u16
    }

    #[inline]
    pub const fn is_wide_tail(self) -> bool {
        (self.meta & Self::WIDE_MASK) == WideTag::WideTail as u16
    }

    #[inline]
    pub const fn is_spacer_head(self) -> bool {
        (self.meta & Self::WIDE_MASK) == WideTag::WideSpacerHead as u16
    }

    #[inline]
    pub const fn is_cluster(self) -> bool {
        self.content >= CLUSTER_BASE
    }

    #[inline]
    pub const fn cluster_id(self) -> Option<u32> {
        if self.content >= CLUSTER_BASE { Some(self.content - CLUSTER_BASE) } else { None }
    }

    #[inline]
    pub const fn scalar(self) -> Option<char> {
        if self.content > 0 && self.content < CLUSTER_BASE { char::from_u32(self.content) } else { None }
    }

    #[inline]
    pub const fn has_text(self) -> bool {
        self.content != 0
    }

    #[inline]
    pub const fn has_hyperlink(self) -> bool {
        self.meta & Self::HAS_HYPERLINK != 0
    }

    #[inline]
    pub fn set_hyperlink(&mut self, on: bool) {
        if on {
            self.meta |= Self::HAS_HYPERLINK;
        } else {
            self.meta &= !Self::HAS_HYPERLINK;
        }
    }

    #[inline]
    pub const fn is_protected(self) -> bool {
        self.meta & Self::PROTECTED != 0
    }

    #[inline]
    pub const fn is_default(self) -> bool {
        self.content == 0 && self.style_id == 0 && self.meta == 0
    }

    /// True if this cell carries no visible content, spacer, tail, style, or link.
    #[inline]
    pub const fn is_empty_for_trim(self) -> bool {
        self.content == 0 && self.style_id == 0 && (self.meta & (Self::WIDE_MASK | Self::HAS_HYPERLINK)) == 0
    }

    /// Clear text/wide content while preserving `style_id` and `HAS_HYPERLINK`
    /// (used for margin-scroll wide-cell splitting matching Ghostty `rowWillBeShifted`).
    #[inline]
    pub fn clear_content_keep_style(&mut self) {
        self.content = 0;
        self.meta &= !Self::WIDE_MASK;
    }
}

/// Engine invariant (`S4`): control codepoints (`C0` `0x00..=0x1F`, `DEL` `0x7F`,
/// `C1` `0x80..=0x9F`) are never stored as cell text scalars.
#[inline]
pub const fn sanitize_scalar_u32(cp: u32) -> u32 {
    if cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f) || cp >= CLUSTER_BASE { 0 } else { cp }
}

/// True if `ch` is a forbidden C0/DEL/C1 control scalar (`S4`).
#[inline]
pub const fn is_control_scalar(ch: char) -> bool {
    let cp = ch as u32;
    cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f)
}

/// OSC 133 semantic row marking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum SemanticPrompt {
    #[default]
    Output = 0,
    Prompt = 1,
    PromptContinuation = 2,
    Input = 3,
}

/// Packed per-row flags stored inside [`RowMeta`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowFlags(pub u8);

impl RowFlags {
    pub const WRAPPED: u8 = 1 << 0;
    pub const WRAP_CONTINUATION: u8 = 1 << 1;
    pub const HAS_STYLES: u8 = 1 << 2;
    pub const HAS_CLUSTERS: u8 = 1 << 3;
    pub const HAS_HYPERLINKS: u8 = 1 << 4;
    pub const HAS_WIDE: u8 = 1 << 5;
    pub const BLANK: u8 = 1 << 6;
    pub const DIRTY: u8 = 1 << 7;

    #[inline]
    pub const fn has(self, flag: u8) -> bool {
        self.0 & flag != 0
    }

    #[inline]
    pub fn set(&mut self, flag: u8, on: bool) {
        if on {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }
}

/// 16-byte per-row header inside a [`Page`].
#[derive(Clone, Copy, Debug)]
pub struct RowMeta {
    /// Engine-owned monotonic row identity (`S3`). A row recycled in place always
    /// receives a fresh `row_id` so multi-subscriber scroll detection never aliases
    /// old and new content.
    pub row_id: u64,
    pub flags: RowFlags,
    pub semantic: SemanticPrompt,
    pub _pad: [u8; 6],
}

const _: () = assert!(std::mem::size_of::<RowMeta>() == 16);

impl RowMeta {
    #[inline]
    pub const fn new_blank(row_id: u64) -> Self {
        Self {
            row_id,
            flags: RowFlags(RowFlags::BLANK | RowFlags::DIRTY),
            semantic: SemanticPrompt::Output,
            _pad: [0; 6],
        }
    }

    #[inline]
    pub const fn wrapped(self) -> bool {
        self.flags.has(RowFlags::WRAPPED)
    }

    #[inline]
    pub const fn wrap_continuation(self) -> bool {
        self.flags.has(RowFlags::WRAP_CONTINUATION)
    }

    #[inline]
    pub const fn is_blank(self) -> bool {
        self.flags.has(RowFlags::BLANK)
    }
}

// ---------------------------------------------------------------------------
// Page-local side tables (zero heap bytes when unused)
// ---------------------------------------------------------------------------

/// Pack a [`Style`] into a fast non-cryptographic hash for page-local style interning.
#[inline]
fn hash_style(s: Style) -> usize {
    #[inline]
    const fn pack_color(c: crate::term::style::StyleColor) -> u32 {
        match c {
            crate::term::style::StyleColor::None => 0,
            crate::term::style::StyleColor::Palette(i) => (1 << 24) | (i as u32),
            crate::term::style::StyleColor::Rgb(rgb) => {
                (2 << 24) | ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | (rgb.b as u32)
            }
        }
    }
    let a = ((pack_color(s.fg_color) as u64) << 32) | (pack_color(s.bg_color) as u64);
    let b = ((pack_color(s.underline_color) as u64) << 16) | (s.flags.0 as u64);
    let mut h = a ^ b.rotate_left(27);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (h ^ (h >> 31)) as usize
}

/// Page-local interned style table (`style_id == 0` is always [`Style::default()`],
/// stored implicitly with zero allocation). Non-default styles occupy `1..=slots.len()`.
///
/// Uses linear scan up to [`STYLE_LINEAR_LIMIT`] (zero hash-table allocation on
/// typical pages) and a flat power-of-two open-addressed index table above it.
/// Compaction uses geometric hysteresis (`next_compact`) so pages with > 4,096
/// live styles stay amortized O(1) instead of rescanning on every insert (`D3`),
/// and bumps `epoch` on every compaction/reset so caches never alias renumbered ids (`D2`).
#[derive(Clone, Debug)]
pub struct PageStyleTable {
    /// Non-default styles (`id = index + 1`).
    slots: Vec<Style>,
    /// Open-addressed index table storing `style_id` (`0` = empty); power-of-two len.
    buckets: Vec<u16>,
    /// Geometric threshold for triggering [`Page::compact_styles`].
    next_compact: usize,
    /// Monotonic epoch incremented whenever style ids are compacted or cleared.
    pub epoch: u64,
}

impl Default for PageStyleTable {
    fn default() -> Self {
        Self { slots: Vec::new(), buckets: Vec::new(), next_compact: STYLE_COMPACT_THRESHOLD, epoch: 0 }
    }
}

impl PageStyleTable {
    #[inline]
    pub fn get(&self, id: u16) -> Style {
        if id == 0 { Style::default() } else { self.slots.get((id - 1) as usize).copied().unwrap_or_default() }
    }

    /// Number of valid style ids including implicit slot 0 (`1 + non_default_count`).
    #[inline]
    pub fn len(&self) -> usize {
        self.slots.len() + 1
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Slice of non-default styles (`style_id = index + 1`).
    #[inline]
    pub fn non_default_styles(&self) -> &[Style] {
        &self.slots
    }

    #[inline]
    pub fn needs_compact(&self) -> bool {
        self.slots.len() >= self.next_compact
    }

    fn rebuild_buckets(&mut self) {
        if self.buckets.is_empty() && self.slots.len() <= STYLE_LINEAR_LIMIT {
            return;
        }
        let need = (self.slots.len() * 2).next_power_of_two().max(64);
        if self.buckets.len() < need {
            self.buckets.resize(need, 0);
        } else {
            self.buckets.fill(0);
        }
        let mask = self.buckets.len() - 1;
        for (i, &st) in self.slots.iter().enumerate() {
            let mut idx = hash_style(st) & mask;
            while self.buckets[idx] != 0 {
                idx = (idx + 1) & mask;
            }
            self.buckets[idx] = (i + 1) as u16;
        }
    }

    pub fn intern(&mut self, style: Style) -> Option<u16> {
        if style.is_default() {
            return Some(0);
        }
        if self.buckets.is_empty() {
            for (i, s) in self.slots.iter().enumerate() {
                if *s == style {
                    return Some((i + 1) as u16);
                }
            }
            let id = (self.slots.len() + 1) as u16;
            self.slots.push(style);
            if self.slots.len() > STYLE_LINEAR_LIMIT {
                self.rebuild_buckets();
            }
            return Some(id);
        }
        let mask = self.buckets.len() - 1;
        let mut idx = hash_style(style) & mask;
        loop {
            let entry = self.buckets[idx];
            if entry == 0 {
                break;
            }
            if self.slots[(entry - 1) as usize] == style {
                return Some(entry);
            }
            idx = (idx + 1) & mask;
        }
        if self.slots.len() >= (u16::MAX as usize) - 1 {
            return None;
        }
        let id = (self.slots.len() + 1) as u16;
        self.slots.push(style);
        if self.slots.len() * 2 >= self.buckets.len() {
            self.rebuild_buckets();
        } else {
            self.buckets[idx] = id;
        }
        Some(id)
    }

    /// Clear entries while retaining backing capacity for zero-alloc page reuse.
    #[inline]
    pub fn clear_retaining_cap(&mut self) {
        self.slots.clear();
        if !self.buckets.is_empty() {
            self.buckets.fill(0);
        }
        self.next_compact = STYLE_COMPACT_THRESHOLD;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

#[derive(Clone, Copy, Debug)]
struct ClusterSlot {
    off: u32,
    len: u16,
    cp_count: u8,
}

/// Page-local UTF-8 grapheme cluster arena (`S5`).
///
/// Stores cluster text contiguously as UTF-8 bytes so consumers read `&str` in
/// O(1) without rebuilding strings from `Vec<char>`. Allocates zero bytes on
/// pages that contain no multi-codepoint clusters, and uses geometric hysteresis
/// on compaction (`D3`) so dense cluster pages never hit an O(N^2) cliff.
#[derive(Clone, Debug)]
pub struct PageClusterTable {
    bytes: Vec<u8>,
    slots: Vec<ClusterSlot>,
    next_compact_slots: usize,
    next_compact_bytes: usize,
    pub epoch: u64,
}

impl Default for PageClusterTable {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            slots: Vec::new(),
            next_compact_slots: CLUSTER_COMPACT_SLOTS,
            next_compact_bytes: CLUSTER_COMPACT_BYTES,
            epoch: 0,
        }
    }
}

impl PageClusterTable {
    #[inline]
    pub fn get(&self, id: u32) -> Option<&str> {
        let slot = *self.slots.get(id as usize)?;
        let start = slot.off as usize;
        let end = start + slot.len as usize;
        let slice = self.bytes.get(start..end)?;
        std::str::from_utf8(slice).ok()
    }

    #[inline]
    pub fn cp_count(&self, id: u32) -> usize {
        self.slots.get(id as usize).map_or(0, |s| s.cp_count as usize)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline]
    pub fn needs_compact(&self) -> bool {
        self.slots.len() >= self.next_compact_slots || self.bytes.len() >= self.next_compact_bytes
    }

    /// Insert a UTF-8 cluster string (enforcing `MAX_CLUSTER_BYTES` and `MAX_CLUSTER_CPS`).
    pub fn insert_str(&mut self, text: &str) -> Option<u32> {
        if text.is_empty() || text.len() > MAX_CLUSTER_BYTES {
            return None;
        }
        let cp_count = text.chars().count();
        if cp_count == 0 || cp_count > MAX_CLUSTER_CPS {
            return None;
        }
        let off = u32::try_from(self.bytes.len()).ok()?;
        let len = u16::try_from(text.len()).ok()?;
        let id = u32::try_from(self.slots.len()).ok()?;
        self.bytes.extend_from_slice(text.as_bytes());
        self.slots.push(ClusterSlot { off, len, cp_count: cp_count as u8 });
        Some(id)
    }

    /// Insert a 2-codepoint cluster directly without a temporary `String`.
    pub fn insert_pair(&mut self, first: char, second: char) -> Option<u32> {
        if is_control_scalar(first) || is_control_scalar(second) {
            return None;
        }
        let mut buf = [0u8; 8];
        let l1 = first.encode_utf8(&mut buf[..4]).len();
        let l2 = second.encode_utf8(&mut buf[l1..l1 + 4]).len();
        let total = l1 + l2;
        let off = u32::try_from(self.bytes.len()).ok()?;
        let id = u32::try_from(self.slots.len()).ok()?;
        self.bytes.extend_from_slice(&buf[..total]);
        self.slots.push(ClusterSlot { off, len: total as u16, cp_count: 2 });
        Some(id)
    }

    /// Append one scalar to an existing cluster. Extends in place when `id` sits
    /// at the tail of `self.bytes` (common combining/ZWJ sequence case).
    pub fn append_char(&mut self, id: u32, ch: char) -> Option<u32> {
        if is_control_scalar(ch) {
            return None;
        }
        let slot = *self.slots.get(id as usize)?;
        if usize::from(slot.cp_count) >= MAX_CLUSTER_CPS {
            return None;
        }
        let mut ch_buf = [0u8; 4];
        let ch_bytes = ch.encode_utf8(&mut ch_buf).as_bytes();
        let new_len = usize::from(slot.len) + ch_bytes.len();
        if new_len > MAX_CLUSTER_BYTES {
            return None;
        }
        let start = slot.off as usize;
        let end = start + usize::from(slot.len);
        if end == self.bytes.len() {
            // Fast in-place extension at tail of arena!
            self.bytes.extend_from_slice(ch_bytes);
            let s = &mut self.slots[id as usize];
            s.len = new_len as u16;
            s.cp_count += 1;
            return Some(id);
        }
        // Copy existing bytes to tail and append `ch_bytes`.
        let new_off = u32::try_from(self.bytes.len()).ok()?;
        let new_id = u32::try_from(self.slots.len()).ok()?;
        self.bytes.reserve(new_len);
        self.bytes.extend_from_within(start..end);
        self.bytes.extend_from_slice(ch_bytes);
        self.slots.push(ClusterSlot { off: new_off, len: new_len as u16, cp_count: slot.cp_count + 1 });
        Some(new_id)
    }

    #[inline]
    pub fn clear_retaining_cap(&mut self) {
        self.bytes.clear();
        self.slots.clear();
        self.next_compact_slots = CLUSTER_COMPACT_SLOTS;
        self.next_compact_bytes = CLUSTER_COMPACT_BYTES;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

/// Key packing `(phys_row, col)` into a `u32` for sparse per-page hyperlink storage.
#[inline]
const fn link_key(phys_row: u16, col: u16) -> u32 {
    ((phys_row as u32) << 16) | (col as u32)
}

// ---------------------------------------------------------------------------
// Page: fixed-capacity slab of 8-byte cells + 16-byte RowMeta + side tables
// ---------------------------------------------------------------------------

/// Compute a cache-friendly row capacity per page (~64 KiB of 8-byte cells at
/// typical widths, clamped to `[16, 128]`).
#[inline]
pub fn default_page_rows(cols: usize) -> usize {
    let cols = cols.max(1);
    let target = 65_536 / (cols * std::mem::size_of::<Cell>());
    target.clamp(16, 128)
}

/// A contiguous page of fixed-width rows.
///
/// Live logical rows occupy physical slots `start_row .. start_row + len_rows`
/// (in scrollback `PageRing` mode) or arbitrary ring slots tracked by
/// `Screen::active_map` (in `max_scrollback == 0` single-page mode).
#[derive(Clone, Debug)]
pub struct Page {
    pub cols: u16,
    pub cap_rows: u16,
    pub start_row: u16,
    pub len_rows: u16,
    cells: Box<[Cell]>,
    meta: Box<[RowMeta]>,
    pub styles: PageStyleTable,
    pub clusters: PageClusterTable,
    pub links: HashMap<u32, u32>,
}

impl Page {
    /// Allocate a new page holding `cap_rows` rows of `cols` cells (all zeroed).
    pub fn new(cols: usize, cap_rows: usize) -> Self {
        let cols_u16 = cols.clamp(1, u16::MAX as usize) as u16;
        let cap_u16 = cap_rows.clamp(1, u16::MAX as usize) as u16;
        let total_cells = usize::from(cols_u16) * usize::from(cap_u16);
        Self {
            cols: cols_u16,
            cap_rows: cap_u16,
            start_row: 0,
            len_rows: 0,
            cells: vec![Cell::DEFAULT; total_cells].into_boxed_slice(),
            meta: vec![RowMeta::new_blank(0); usize::from(cap_u16)].into_boxed_slice(),
            styles: PageStyleTable::default(),
            clusters: PageClusterTable::default(),
            links: HashMap::new(),
        }
    }

    #[inline]
    pub fn cols(&self) -> usize {
        usize::from(self.cols)
    }

    #[inline]
    pub fn cap_rows(&self) -> usize {
        usize::from(self.cap_rows)
    }

    #[inline]
    pub fn len_rows(&self) -> usize {
        usize::from(self.len_rows)
    }

    #[inline]
    pub fn has_tail_capacity(&self) -> bool {
        usize::from(self.start_row) + usize::from(self.len_rows) < usize::from(self.cap_rows)
    }

    /// Reset this page in place for reuse at the tail of the ring (zero heap allocations).
    pub fn reset_in_place(&mut self) {
        self.start_row = 0;
        self.len_rows = 0;
        self.styles.clear_retaining_cap();
        self.clusters.clear_retaining_cap();
        self.links.clear();
        // Mark all physical slots non-blank so newly claimed slots clear their cells cleanly.
        for m in &mut self.meta {
            m.row_id = 0;
            m.flags = RowFlags(RowFlags::DIRTY);
            m.semantic = SemanticPrompt::Output;
        }
    }

    /// Append one blank row at the tail of this page and return its `phys_row`.
    /// Caller must ensure [`Self::has_tail_capacity`] is true.
    #[inline]
    pub fn push_blank_row(&mut self, row_id: u64, blank_style: &Style) -> u16 {
        let phys = self.start_row + self.len_rows;
        self.len_rows += 1;
        self.init_blank_phys_row(phys, row_id, blank_style);
        phys
    }

    /// Initialize physical row `phys` as a fresh blank row carrying `row_id` and
    /// `blank_style`'s background (BCE). Avoids clearing cells if already default-blank.
    pub fn init_blank_phys_row(&mut self, phys: u16, row_id: u64, blank_style: &Style) {
        let bg_style = blank_style.blank_bg();
        let style_id = if bg_style.is_default() { 0 } else { self.intern_style(bg_style) };
        let blank_cell = Cell::blank(style_id);
        let old_flags = self.meta[usize::from(phys)].flags;

        if old_flags.has(RowFlags::HAS_HYPERLINKS) && !self.links.is_empty() {
            self.clear_row_links(phys);
        }

        let need_fill = !(old_flags.has(RowFlags::BLANK) && style_id == 0);
        if need_fill {
            let cols = usize::from(self.cols);
            let off = usize::from(phys) * cols;
            self.cells[off..off + cols].fill(blank_cell);
        }

        let mut flags = RowFlags(RowFlags::DIRTY);
        if style_id == 0 {
            flags.set(RowFlags::BLANK, true);
        } else {
            flags.set(RowFlags::HAS_STYLES, true);
        }
        self.meta[usize::from(phys)] = RowMeta { row_id, flags, semantic: SemanticPrompt::Output, _pad: [0; 6] };
    }

    /// Clear an existing physical row in place (preserving its `row_id` — used by
    /// `ED`/`EL 2`, where the row stays in place; scroll eviction uses
    /// [`Self::init_blank_phys_row`] with a fresh `row_id`!).
    pub fn clear_phys_row_in_place(&mut self, phys: u16, blank_style: &Style) {
        let row_id = self.meta[usize::from(phys)].row_id;
        self.init_blank_phys_row(phys, row_id, blank_style);
    }

    #[inline]
    pub fn meta(&self, phys: u16) -> &RowMeta {
        &self.meta[usize::from(phys)]
    }

    #[inline]
    pub fn meta_mut(&mut self, phys: u16) -> &mut RowMeta {
        &mut self.meta[usize::from(phys)]
    }

    #[inline]
    pub fn row_cells(&self, phys: u16) -> &[Cell] {
        let cols = usize::from(self.cols);
        let off = usize::from(phys) * cols;
        &self.cells[off..off + cols]
    }

    #[inline]
    pub fn row_cells_mut(&mut self, phys: u16) -> &mut [Cell] {
        let cols = usize::from(self.cols);
        let off = usize::from(phys) * cols;
        &mut self.cells[off..off + cols]
    }

    /// Approximate heap bytes currently owned by this page (cells + row metadata + side tables).
    pub fn memory_usage_bytes(&self) -> usize {
        self.cells.len() * std::mem::size_of::<Cell>()
            + self.meta.len() * std::mem::size_of::<RowMeta>()
            + self.styles.slots.capacity() * std::mem::size_of::<Style>()
            + self.styles.buckets.capacity() * std::mem::size_of::<u16>()
            + self.clusters.bytes.capacity()
            + self.clusters.slots.capacity() * std::mem::size_of::<ClusterSlot>()
            + self.links.capacity() * (std::mem::size_of::<u32>() * 2 + 8)
    }

    /// Copy one physical row to another within the SAME page with zero heap allocation
    /// (preserves `row_id`, style ids, cluster ids, and copies any row hyperlinks).
    pub fn copy_row_within(&mut self, src_phys: u16, dst_phys: u16) {
        if src_phys == dst_phys {
            return;
        }
        let cols = usize::from(self.cols);
        let src_meta = self.meta[usize::from(src_phys)];
        if self.meta[usize::from(dst_phys)].flags.has(RowFlags::HAS_HYPERLINKS) && !self.links.is_empty() {
            self.clear_row_links(dst_phys);
        }
        let src_off = usize::from(src_phys) * cols;
        let dst_off = usize::from(dst_phys) * cols;
        self.cells.copy_within(src_off..src_off + cols, dst_off);
        if src_meta.flags.has(RowFlags::HAS_HYPERLINKS) && !self.links.is_empty() {
            for x in 0..cols {
                if self.cells[dst_off + x].has_hyperlink() {
                    let lid = self.get_hyperlink(src_phys, x as u16);
                    if lid != 0 {
                        self.set_hyperlink(dst_phys, x as u16, lid);
                    }
                }
            }
        }
        let mut m = src_meta;
        m.flags.set(RowFlags::DIRTY, true);
        self.meta[usize::from(dst_phys)] = m;
    }

    /// Intern a style in this page, compacting unreferenced styles first if at geometric threshold.
    #[inline]
    pub fn intern_style(&mut self, style: Style) -> u16 {
        if style.is_default() {
            return 0;
        }
        if self.styles.needs_compact() {
            self.compact_styles();
        }
        if let Some(id) = self.styles.intern(style) {
            return id;
        }
        self.compact_styles();
        self.styles.intern(style).unwrap_or(0)
    }

    /// Reclaim styles unreferenced by any live row in this page (zero heap allocation
    /// when `slots.len() <= STYLE_COMPACT_THRESHOLD`).
    pub fn compact_styles(&mut self) {
        let old_len = self.styles.slots.len();
        if old_len == 0 {
            return;
        }
        let mut stack_remap = [0u16; STYLE_COMPACT_THRESHOLD + 1];
        let mut heap_remap: Vec<u16>;
        let remap: &mut [u16] = if old_len <= STYLE_COMPACT_THRESHOLD {
            &mut stack_remap[..=old_len]
        } else {
            heap_remap = vec![0u16; old_len + 1];
            &mut heap_remap
        };

        // Pass 1: mark referenced style ids.
        let cols = usize::from(self.cols);
        let start = usize::from(self.start_row);
        let end = start + usize::from(self.len_rows);
        for phys in start..end {
            if !self.meta[phys].flags.has(RowFlags::HAS_STYLES) {
                continue;
            }
            let off = phys * cols;
            for cell in &mut self.cells[off..off + cols] {
                let old = cell.style_id as usize;
                if old == 0 || old > old_len {
                    cell.style_id = 0;
                } else {
                    remap[old] = 1;
                }
            }
        }

        // Pass 2: compact `self.styles.slots` in place and assign final 1-based ids.
        let mut kept = 0usize;
        for (old, slot_remap) in remap.iter_mut().enumerate().take(old_len + 1).skip(1) {
            if *slot_remap != 0 {
                let new_id = (kept + 1) as u16;
                self.styles.slots[kept] = self.styles.slots[old - 1];
                *slot_remap = new_id;
                kept += 1;
            }
        }
        self.styles.slots.truncate(kept);

        // Pass 3: rewrite cell style_ids and refresh `HAS_STYLES`.
        for phys in start..end {
            if !self.meta[phys].flags.has(RowFlags::HAS_STYLES) {
                continue;
            }
            let off = phys * cols;
            let mut any_styled = false;
            for cell in &mut self.cells[off..off + cols] {
                let old = cell.style_id as usize;
                if old != 0 {
                    cell.style_id = remap[old];
                    any_styled = true;
                }
            }
            self.meta[phys].flags.set(RowFlags::HAS_STYLES, any_styled);
        }

        // Geometric hysteresis (`D3`) + monotonic epoch (`D2d`): prevents O(N^2) rescanning
        // when live styles exceed `STYLE_COMPACT_THRESHOLD` and invalidates all cached ids.
        self.styles.next_compact = (kept.saturating_mul(2)).clamp(STYLE_COMPACT_THRESHOLD, (u16::MAX as usize) - 1);
        self.styles.epoch = self.styles.epoch.wrapping_add(1);
        self.styles.rebuild_buckets();
    }

    /// Reclaim clusters unreferenced by any live row in this page (zero heap allocation
    /// in place when `slots.len() <= CLUSTER_COMPACT_SLOTS`).
    pub fn compact_clusters(&mut self) {
        let old_len = self.clusters.slots.len();
        if old_len == 0 {
            return;
        }
        let mut stack_remap = [u32::MAX; CLUSTER_COMPACT_SLOTS];
        let mut heap_remap: Vec<u32>;
        let remap: &mut [u32] = if old_len <= CLUSTER_COMPACT_SLOTS {
            &mut stack_remap[..old_len]
        } else {
            heap_remap = vec![u32::MAX; old_len];
            &mut heap_remap
        };

        // Pass 1: mark live cluster ids.
        let cols = usize::from(self.cols);
        let start = usize::from(self.start_row);
        let end = start + usize::from(self.len_rows);
        for phys in start..end {
            if !self.meta[phys].flags.has(RowFlags::HAS_CLUSTERS) {
                continue;
            }
            let off = phys * cols;
            for cell in &mut self.cells[off..off + cols] {
                let Some(old_id) = cell.cluster_id() else { continue };
                let old_idx = old_id as usize;
                if old_idx >= old_len {
                    cell.content = 0;
                } else {
                    remap[old_idx] = 1;
                }
            }
        }

        // Pass 2: compact `bytes` and `slots` in place (`slot.off` is monotonically non-decreasing).
        let mut write_byte = 0usize;
        let mut write_slot = 0usize;
        for (old_idx, slot_remap) in remap.iter_mut().enumerate().take(old_len) {
            if *slot_remap != u32::MAX {
                let slot = self.clusters.slots[old_idx];
                let s = slot.off as usize;
                let len = usize::from(slot.len);
                if write_byte != s {
                    self.clusters.bytes.copy_within(s..s + len, write_byte);
                }
                self.clusters.slots[write_slot] =
                    ClusterSlot { off: write_byte as u32, len: slot.len, cp_count: slot.cp_count };
                *slot_remap = write_slot as u32;
                write_byte += len;
                write_slot += 1;
            }
        }
        self.clusters.bytes.truncate(write_byte);
        self.clusters.slots.truncate(write_slot);

        // Pass 3: rewrite cell cluster ids and refresh `HAS_CLUSTERS`.
        for phys in start..end {
            if !self.meta[phys].flags.has(RowFlags::HAS_CLUSTERS) {
                continue;
            }
            let off = phys * cols;
            let mut any_cluster = false;
            for cell in &mut self.cells[off..off + cols] {
                let Some(old_id) = cell.cluster_id() else { continue };
                let new_id = remap[old_id as usize];
                cell.content = CLUSTER_BASE + new_id;
                any_cluster = true;
            }
            self.meta[phys].flags.set(RowFlags::HAS_CLUSTERS, any_cluster);
        }
        // Geometric hysteresis (`D3`) + monotonic epoch (`D2`): prevents O(N^2) rescanning
        // when live clusters exceed `CLUSTER_COMPACT_SLOTS` / `CLUSTER_COMPACT_BYTES`.
        self.clusters.next_compact_slots = (write_slot.saturating_mul(2)).max(CLUSTER_COMPACT_SLOTS);
        self.clusters.next_compact_bytes = (write_byte.saturating_mul(2)).max(CLUSTER_COMPACT_BYTES);
        self.clusters.epoch = self.clusters.epoch.wrapping_add(1);
    }

    /// Insert a cluster string into this page (compacting first if over threshold).
    pub fn insert_cluster_str(&mut self, text: &str) -> Option<u32> {
        if self.clusters.needs_compact() {
            self.compact_clusters();
        }
        self.clusters.insert_str(text)
    }

    /// Insert a 2-scalar cluster into this page (compacting first if over threshold).
    pub fn insert_cluster_pair(&mut self, first: char, second: char) -> Option<u32> {
        if self.clusters.needs_compact() {
            self.compact_clusters();
        }
        self.clusters.insert_pair(first, second)
    }

    /// Append a scalar to an existing cluster in this page (compacting first if over threshold).
    pub fn append_cluster_char(&mut self, id: u32, ch: char) -> Option<u32> {
        // Avoid compacting while `id` is live in the caller's hand unless arena would overflow.
        if let Some(new_id) = self.clusters.append_char(id, ch) {
            return Some(new_id);
        }
        None
    }

    #[inline]
    pub fn get_hyperlink(&self, phys: u16, col: u16) -> u32 {
        if self.links.is_empty() { 0 } else { self.links.get(&link_key(phys, col)).copied().unwrap_or(0) }
    }

    #[inline]
    pub fn set_hyperlink(&mut self, phys: u16, col: u16, link_id: u32) {
        let key = link_key(phys, col);
        if link_id == 0 {
            if !self.links.is_empty() {
                self.links.remove(&key);
            }
        } else {
            self.links.insert(key, link_id);
            self.meta[usize::from(phys)].flags.set(RowFlags::HAS_HYPERLINKS, true);
        }
    }

    pub fn clear_row_links(&mut self, phys: u16) {
        if !self.links.is_empty() {
            self.links.retain(|&k, _| (k >> 16) as u16 != phys);
        }
        self.meta[usize::from(phys)].flags.set(RowFlags::HAS_HYPERLINKS, false);
    }

    /// Step back to the head column if `col` lands on a `WideTail`.
    #[inline]
    pub fn head_of(&self, phys: u16, col: usize) -> usize {
        if col > 0 && col < usize::from(self.cols) && self.row_cells(phys)[col].is_wide_tail() { col - 1 } else { col }
    }

    /// Split any wide character touching `col` on physical row `phys`, replacing both
    /// halves with blank cells carrying `pen`'s background (`BCE`) and clearing links.
    pub fn split_wide_at(&mut self, phys: u16, col: usize, pen: &Style) {
        let cols = usize::from(self.cols);
        if col >= cols || !self.meta[usize::from(phys)].flags.has(RowFlags::HAS_WIDE) {
            return;
        }
        let cell = self.row_cells(phys)[col];
        let pair = if cell.is_wide_head() && col + 1 < cols {
            Some((col, col + 1))
        } else if cell.is_wide_tail() && col > 0 {
            Some((col - 1, col))
        } else {
            None
        };
        let Some((c0, c1)) = pair else { return };
        let bg = pen.blank_bg();
        let blank_sid = if bg.is_default() { 0 } else { self.intern_style(bg) };
        let blank = Cell::blank(blank_sid);
        let has_links = self.meta[usize::from(phys)].flags.has(RowFlags::HAS_HYPERLINKS);
        let row = self.row_cells_mut(phys);
        let l0 = row[c0].has_hyperlink();
        let l1 = row[c1].has_hyperlink();
        row[c0] = blank;
        row[c1] = blank;
        if blank_sid != 0 {
            self.meta[usize::from(phys)].flags.set(RowFlags::HAS_STYLES, true);
        }
        if has_links && (l0 || l1) {
            self.set_hyperlink(phys, c0 as u16, 0);
            self.set_hyperlink(phys, c1 as u16, 0);
        }
        self.meta[usize::from(phys)].flags.set(RowFlags::DIRTY, true);
    }

    /// True if any cell on physical row `phys` has visible text (matches Ghostty `hasTextAny`).
    #[inline]
    pub fn row_has_text(&self, phys: u16) -> bool {
        if self.meta[usize::from(phys)].is_blank() {
            return false;
        }
        self.row_cells(phys).iter().any(|c| c.has_text())
    }

    /// Length of row `phys` up to and including the last non-empty cell (for reflow trimming).
    #[inline]
    pub fn trimmed_len(&self, phys: u16) -> usize {
        if self.meta[usize::from(phys)].is_blank() {
            return 0;
        }
        let cells = self.row_cells(phys);
        let mut end = cells.len();
        while end > 0 && cells[end - 1].is_empty_for_trim() {
            end -= 1;
        }
        end
    }
}

// ---------------------------------------------------------------------------
// Unified read-only RowView (S6) — valid for viewport and scrollback rows alike
// ---------------------------------------------------------------------------

/// Zero-allocation read-only view of one logical row in either the viewport or
/// scrollback (`S6`).
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    page: &'a Page,
    phys_row: u16,
    row_gen: u64,
}

impl<'a> RowView<'a> {
    #[inline]
    pub(crate) fn new(page: &'a Page, phys_row: u16, row_gen: u64) -> Self {
        Self { page, phys_row, row_gen }
    }

    /// Engine-owned monotonic row identity (`S3`).
    #[inline]
    pub fn row_id(&self) -> u64 {
        self.page.meta(self.phys_row).row_id
    }

    /// Active-area row mutation generation (`0` for scrollback rows, `S3`).
    #[inline]
    pub fn row_gen(&self) -> u64 {
        self.row_gen
    }

    /// Contiguous slice of packed 8-byte cells for this row (`len == cols`).
    #[inline]
    pub fn cells(&self) -> &'a [Cell] {
        self.page.row_cells(self.phys_row)
    }

    #[inline]
    pub fn wrapped(&self) -> bool {
        self.page.meta(self.phys_row).wrapped()
    }

    #[inline]
    pub fn wrap_continuation(&self) -> bool {
        self.page.meta(self.phys_row).wrap_continuation()
    }

    #[inline]
    pub fn semantic(&self) -> SemanticPrompt {
        self.page.meta(self.phys_row).semantic
    }

    #[inline]
    pub fn has_styles(&self) -> bool {
        self.page.meta(self.phys_row).flags.has(RowFlags::HAS_STYLES)
    }

    #[inline]
    pub fn has_clusters(&self) -> bool {
        self.page.meta(self.phys_row).flags.has(RowFlags::HAS_CLUSTERS)
    }

    #[inline]
    pub fn has_hyperlinks(&self) -> bool {
        self.page.meta(self.phys_row).flags.has(RowFlags::HAS_HYPERLINKS)
    }

    #[inline]
    pub fn has_wide(&self) -> bool {
        self.page.meta(self.phys_row).flags.has(RowFlags::HAS_WIDE)
    }

    #[inline]
    pub fn is_blank(&self) -> bool {
        self.page.meta(self.phys_row).is_blank()
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.page.meta(self.phys_row).flags.has(RowFlags::DIRTY)
    }

    /// Resolve a page-local `style_id` (`0` = [`Style::default()`]).
    #[inline]
    pub fn style(&self, style_id: u16) -> Style {
        self.page.styles.get(style_id)
    }

    /// Direct access to the page's style table for O(1) remap-array construction in Stage 3.
    #[inline]
    pub fn page_styles(&self) -> &'a PageStyleTable {
        &self.page.styles
    }

    /// Resolve a `Cell::content >= CLUSTER_BASE` into its UTF-8 cluster `&str` (`S5`).
    #[inline]
    pub fn cluster(&self, content: u32) -> Option<&'a str> {
        if content >= CLUSTER_BASE { self.page.clusters.get(content - CLUSTER_BASE) } else { None }
    }

    /// Global 1-based hyperlink id for `col` (`0` = no hyperlink).
    #[inline]
    pub fn hyperlink_id(&self, col: usize) -> u32 {
        let cells = self.cells();
        if col >= cells.len() || !self.has_hyperlinks() {
            return 0;
        }
        let head = self.page.head_of(self.phys_row, col);
        if !cells[head].has_hyperlink() {
            return 0;
        }
        self.page.get_hyperlink(self.phys_row, head as u16)
    }

    /// Append one cell's text representation to `out`.
    #[inline]
    pub fn push_cell_text(&self, cell: Cell, out: &mut String) {
        if cell.is_wide_tail() || cell.is_spacer_head() {
            return;
        }
        if cell.content == 0 {
            out.push(' ');
        } else if let Some(s) = self.cluster(cell.content) {
            out.push_str(s);
        } else if let Some(ch) = cell.scalar() {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }

    /// Plain text of the row with trailing spaces trimmed (for capture/tests).
    pub fn text(&self) -> String {
        let mut s = String::new();
        for &cell in self.cells() {
            self.push_cell_text(cell, &mut s);
        }
        while s.ends_with(' ') {
            s.pop();
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::style::{StyleColor, StyleFlags};

    /// Unit contract (`S1`): `Cell` is packed to exactly 8 bytes and preserves the
    /// wire `CLUSTER_BASE = 0x11_0000` content convention and wide-width LUT.
    #[test]
    fn cell_layout_is_8_bytes_with_wire_cluster_base_and_width_lut() {
        assert_eq!(std::mem::size_of::<Cell>(), 8);
        assert_eq!(std::mem::size_of::<RowMeta>(), 16);
        assert_eq!(CLUSTER_BASE, 0x11_0000);

        assert_eq!(Cell::DEFAULT.width(), 1);
        assert_eq!(Cell::from_char('A', 0, WideTag::Narrow, false).width(), 1);
        assert_eq!(Cell::from_char('漢', 3, WideTag::Wide, true).width(), 2);
        assert_eq!(Cell::wide_tail(3, true).width(), 0);
        assert_eq!(Cell::spacer_head(0, false).width(), 1);

        let cl = Cell::from_cluster(7, 2, WideTag::Wide, false);
        assert!(cl.is_cluster());
        assert_eq!(cl.content, CLUSTER_BASE + 7);
        assert_eq!(cl.cluster_id(), Some(7));
        assert_eq!(cl.scalar(), None);
        assert_eq!(cl.width(), 2);
    }

    /// Unit contract (`S4`): C0/DEL/C1 control scalars are never stored in `Cell::content`.
    #[test]
    fn cell_rejects_control_scalars() {
        assert_eq!(Cell::from_char('\0', 0, WideTag::Narrow, false).content, 0);
        assert_eq!(Cell::from_char('\n', 0, WideTag::Narrow, false).content, 0);
        assert_eq!(Cell::from_char('\x1b', 0, WideTag::Narrow, false).content, 0);
        assert_eq!(Cell::from_char('\x7f', 0, WideTag::Narrow, false).content, 0);
        assert_eq!(Cell::from_char('\u{0085}', 0, WideTag::Narrow, false).content, 0);
        assert_eq!(Cell::from_char(' ', 0, WideTag::Narrow, false).content, b' ' as u32);
    }

    /// Unit contract (`S5`): page-local cluster arena stores UTF-8 bytes directly
    /// and extends tail clusters in place without reallocating new ids.
    #[test]
    fn cluster_arena_stores_utf8_and_extends_tail_in_place() {
        let mut tbl = PageClusterTable::default();
        let id = tbl.insert_pair('e', '\u{0301}').unwrap();
        assert_eq!(tbl.get(id), Some("e\u{0301}"));
        let id2 = tbl.append_char(id, '\u{0308}').unwrap();
        assert_eq!(id2, id);
        assert_eq!(tbl.get(id), Some("e\u{0301}\u{0308}"));
        assert_eq!(tbl.cp_count(id), 3);
    }

    #[test]
    fn wide_split_clears_both_halves() {
        let mut page = Page::new(6, 2);
        let phys = page.push_blank_row(1, &Style::default());
        let mut st = Style::default();
        st.flags.set(StyleFlags::BOLD, true);
        let sid = page.intern_style(st);
        let row = page.row_cells_mut(phys);
        row[0] = Cell::from_char('漢', sid, WideTag::Wide, false);
        row[1] = Cell::wide_tail(sid, false);
        page.meta_mut(phys).flags.set(RowFlags::HAS_WIDE | RowFlags::HAS_STYLES, true);
        page.meta_mut(phys).flags.set(RowFlags::BLANK, false);

        page.split_wide_at(phys, 1, &Style::default());
        assert_eq!(page.row_cells(phys)[0], Cell::DEFAULT);
        assert_eq!(page.row_cells(phys)[1], Cell::DEFAULT);
    }

    #[test]
    fn style_table_compacts_unreferenced_styles() {
        let mut page = Page::new(4, 2);
        let phys = page.push_blank_row(1, &Style::default());
        let mut live_style = Style { fg_color: StyleColor::Palette(42), ..Default::default() };
        live_style.flags.set(StyleFlags::ITALIC, true);
        for i in 1..=20u8 {
            let _ = page.intern_style(Style { fg_color: StyleColor::Palette(i), ..Default::default() });
        }
        let sid = page.intern_style(live_style);
        page.row_cells_mut(phys)[0] = Cell::ascii(b'x', sid, false);
        page.meta_mut(phys).flags.set(RowFlags::HAS_STYLES, true);
        page.meta_mut(phys).flags.set(RowFlags::BLANK, false);

        page.compact_styles();
        assert_eq!(page.styles.non_default_styles().len(), 1);
        let new_sid = page.row_cells(phys)[0].style_id;
        assert_eq!(page.styles.get(new_sid), live_style);
    }

    /// Unit contract (`S5`): in-place cluster compaction reclaims overwritten clusters while
    /// preserving live cluster UTF-8 bytes and rewriting cell cluster ids accurately.
    #[test]
    fn cluster_table_compacts_in_place_preserving_live_entries() {
        let mut page = Page::new(4, 2);
        let phys = page.push_blank_row(1, &Style::default());
        for _ in 0..32 {
            let _ = page.insert_cluster_pair('a', '\u{0301}');
        }
        let cid_live = page.insert_cluster_str("👨\u{200d}👩").unwrap();
        page.row_cells_mut(phys)[0] = Cell::from_cluster(cid_live, 0, WideTag::Wide, false);
        page.row_cells_mut(phys)[1] = Cell::wide_tail(0, false);
        page.meta_mut(phys).flags.set(RowFlags::HAS_CLUSTERS | RowFlags::HAS_WIDE, true);
        page.meta_mut(phys).flags.set(RowFlags::BLANK, false);

        page.compact_clusters();
        let new_cell = page.row_cells(phys)[0];
        let new_cid = new_cell.cluster_id().unwrap();
        assert_eq!(new_cid, 0);
        assert_eq!(page.clusters.get(new_cid), Some("👨\u{200d}👩"));
    }

    /// Unit contract (`D3`): geometric hysteresis on style and cluster compaction prevents an
    /// O(N^2) rescan cliff when live entries on a single page exceed the initial thresholds.
    #[test]
    fn compaction_hysteresis_bounds_rescans_logarithmically_above_threshold() {
        // 10,000 live unique styles on one page (100x100): geometric threshold 4096 -> 8192 -> 16384
        // triggers at most 2 compactions (instead of 5,904!).
        let mut page = Page::new(100, 100);
        for r in 0..100usize {
            let phys = page.push_blank_row((r + 1) as u64, &Style::default());
            page.meta_mut(phys).flags.set(RowFlags::HAS_STYLES | RowFlags::BLANK, true);
            page.meta_mut(phys).flags.set(RowFlags::BLANK, false);
            for c in 0..100usize {
                let idx = (r * 100 + c + 1) as u32;
                let st = Style {
                    fg_color: StyleColor::Rgb(crate::term::color::Rgb::new(
                        ((idx >> 16) & 0xff) as u8,
                        ((idx >> 8) & 0xff) as u8,
                        (idx & 0xff) as u8,
                    )),
                    ..Default::default()
                };
                let sid = page.intern_style(st);
                page.row_cells_mut(phys)[c] = Cell::ascii(b'a', sid, false);
            }
        }
        assert!(
            page.styles.epoch <= 2,
            "expected <= 2 style compactions for 10k live styles, got {}",
            page.styles.epoch
        );

        // 5,000 live clusters on one page (100x50): geometric threshold 2048 -> 4096 -> 8192
        // triggers at most 2 compactions (instead of 2,952!).
        let mut cpage = Page::new(100, 50);
        for r in 0..50usize {
            let phys = cpage.push_blank_row((r + 1) as u64, &Style::default());
            cpage.meta_mut(phys).flags.set(RowFlags::HAS_CLUSTERS, true);
            cpage.meta_mut(phys).flags.set(RowFlags::BLANK, false);
            for c in 0..100usize {
                let cid = cpage.insert_cluster_pair('e', '\u{0301}').unwrap();
                cpage.row_cells_mut(phys)[c] = Cell::from_cluster(cid, 0, WideTag::Narrow, false);
            }
        }
        assert!(
            cpage.clusters.epoch <= 2,
            "expected <= 2 cluster compactions for 5k live clusters, got {}",
            cpage.clusters.epoch
        );
    }
}
