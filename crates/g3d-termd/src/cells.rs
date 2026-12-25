//! Protocol 1.11/1.14/1.15 `CELLS` (`0x86`) snapshot and delta encoder for `Owner`.
//!
//! Reads visible cells directly from `g3d-vt`'s unified [`g3d_vt::RowView`] (`S6`) and
//! engine-owned monotonic `(row_id, row_gen)` (`S3`), using direct `S1`/`S2` wire-aligned
//! cell & style encoding with per-page O(1) style-remap arrays and zero FFI.

use g3d_vt::{
    ActiveScreen, CLUSTER_BASE, CursorStyle, Mode as VtMode, RowView, Style, StyleColor, StyleFlags, Terminal,
    Underline, WideTag,
};
use g3d_wire::cells::{
    CELLS_CLUSTER_BASE, CELLS_FORMAT_VER, CELLS_MAX_CLUSTER_BYTES, CELLS_MAX_URI_BYTES, CellsFrame, CellsHeader,
    ColorOverrides, ColorSpec, PaletteOverride, ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan,
    WireRow, WireStyle, cell_attrs, cells_flags, encode_cells_body, row_flags,
};
use std::collections::HashMap;
use std::sync::Arc;

// Compile-time pins verifying Stage 2 `S1`/`S2` wire alignment against `g3d_wire::cells`.
const _: () = {
    assert!(CLUSTER_BASE == CELLS_CLUSTER_BASE);
    assert!(StyleFlags::BOLD == cell_attrs::BOLD);
    assert!(StyleFlags::FAINT == cell_attrs::DIM);
    assert!(StyleFlags::ITALIC == cell_attrs::ITALIC);
    assert!(StyleFlags::BLINK == cell_attrs::BLINK);
    assert!(StyleFlags::INVERSE == cell_attrs::INVERSE);
    assert!(StyleFlags::INVISIBLE == cell_attrs::CONCEAL);
    assert!(StyleFlags::STRIKETHROUGH == cell_attrs::STRIKE);
    assert!(StyleFlags::OVERLINE == cell_attrs::OVERLINE);
    assert!(StyleFlags::UNDERLINE_SHIFT == cell_attrs::UNDERLINE_SHIFT);
    assert!(StyleFlags::UNDERLINE_MASK == cell_attrs::UNDERLINE_MASK);
    assert!(Underline::None as u16 == cell_attrs::UNDERLINE_NONE);
    assert!(Underline::Single as u16 == cell_attrs::UNDERLINE_SINGLE);
    assert!(Underline::Double as u16 == cell_attrs::UNDERLINE_DOUBLE);
    assert!(Underline::Curly as u16 == cell_attrs::UNDERLINE_CURLY);
    assert!(Underline::Dotted as u16 == cell_attrs::UNDERLINE_DOTTED);
    assert!(Underline::Dashed as u16 == cell_attrs::UNDERLINE_DASHED);
};

/// One subscriber-independent encoded `CELLS` body (payload bytes `16..end`) ready to be
/// prefixed with [`g3d_wire::cells_head`] per live subscriber.
pub struct EncodedCells {
    pub is_full: bool,
    pub body: Arc<[u8]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CursorSnap {
    col: u16,
    row: u16,
    flags: u8,
}

/// Per-subscriber `Mode::Cells` baseline (a few hundred bytes for a normal terminal).
///
/// Captures the terminal screen state as of the last live `CELLS` frame queued for one
/// subscriber, so [`CellsTracker`] can diff against each subscriber independently using
/// `g3d-vt`'s terminal-wide monotonic `(row_id, row_gen)` counters.
#[derive(Clone, Debug, Default)]
pub struct CellsBaseline {
    /// `0` when unsynced / invalidated / lagging / suspended / viewing scrollback (next live
    /// frame must be `FULL`).
    epoch: u64,
    /// `CellsTracker` revision at which this baseline was captured.
    last_gen: u64,
    /// Max engine `row_gen` observed across viewport rows when this baseline was captured.
    engine_gen: u64,
    row_ids: Vec<u64>,
    cursor: CursorSnap,
    colors: ColorOverrides,
    sync_active: bool,
    reverse_video: bool,
}

impl CellsBaseline {
    /// Clears this baseline so the next live `CELLS` frame for this subscriber is `FULL`.
    pub fn reset(&mut self) {
        self.epoch = 0;
        self.last_gen = 0;
        self.engine_gen = 0;
        self.row_ids.clear();
        self.cursor = CursorSnap::default();
        self.colors = ColorOverrides::default();
        self.sync_active = false;
        self.reverse_video = false;
    }

    /// Cache key for sharing one encoded `CELLS` body across subscribers in the same flush:
    /// `None` means `FULL`; `Some((epoch, last_gen))` uniquely identifies a synced baseline.
    pub fn cache_key(&self, cur_epoch: u64) -> Option<(u64, u64)> {
        (self.epoch != 0 && self.epoch == cur_epoch).then_some((self.epoch, self.last_gen))
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn last_gen(&self) -> u64 {
        self.last_gen
    }
}

struct TrackerState {
    synced: bool,
    /// Increments on initial sync, dimension change, alt-screen switch, or after `invalidate()`.
    epoch: u64,
    /// Monotonic revision of visible screen state; advances whenever a `sync()` sees any row id,
    /// row generation, cursor, color override, `SYNC_OUTPUT`, `sync_epoch`, or `REVERSE_COLORS`
    /// change.
    rev: u64,
    cur_dims: (u16, u16),
    cur_alt_screen: bool,
    cur_row_ids: Vec<u64>,
    cur_row_gen: Vec<u64>,
    cur_max_engine_gen: u64,
    cur_cursor: CursorSnap,
    cur_colors: ColorOverrides,
    cur_sync_active: bool,
    cur_sync_epoch: u64,
    cur_reverse_video: bool,
    row_selected: Vec<bool>,
}

/// Lightweight per-terminal `CELLS` change tracker over `g3d-vt`'s monotonic `(row_id, row_gen)`.
pub struct CellsTracker {
    state: TrackerState,
}

/// A live screen snapshot synchronized once with `term`.
///
/// Multiple subscribers with different [`CellsBaseline`]s can encode their respective `FULL` or
/// delta `CELLS` frames from this single view.
pub struct SyncedCells<'a, 't> {
    state: &'a mut TrackerState,
    term: &'t Terminal,
}

impl CellsTracker {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            state: TrackerState {
                synced: false,
                epoch: 0,
                rev: 0,
                cur_dims: (0, 0),
                cur_alt_screen: false,
                cur_row_ids: Vec::new(),
                cur_row_gen: Vec::new(),
                cur_max_engine_gen: 0,
                cur_cursor: CursorSnap::default(),
                cur_colors: ColorOverrides::default(),
                cur_sync_active: false,
                cur_sync_epoch: 0,
                cur_reverse_video: false,
                row_selected: Vec::new(),
            },
        })
    }

    /// Marks the cached state stale (e.g. after a resize, encode error, or when no live
    /// `Mode::Cells` subscribers remain). The next [`sync`](Self::sync) starts a new `epoch`,
    /// forcing `FULL` for every subscriber whose baseline came from an earlier epoch.
    pub fn invalidate(&mut self) {
        self.state.synced = false;
    }

    /// Returns whether `baseline` is behind this tracker's latest synced screen state (or the
    /// tracker itself has not yet synced).
    pub fn has_pending_for(&self, baseline: &CellsBaseline) -> bool {
        !self.state.synced || baseline.epoch != self.state.epoch || baseline.last_gen < self.state.rev
    }

    /// Samples `term`'s viewport `(row_id, row_gen)`, cursor, colors, and modes once, returning a
    /// [`SyncedCells`] view that can encode any number of per-subscriber `FULL` or delta frames.
    pub fn sync<'a, 't>(
        &'a mut self,
        term: &'t Terminal,
        suppress_sync_active: bool,
        sync_epoch: u64,
    ) -> Result<SyncedCells<'a, 't>, String> {
        let screen = term.screen();
        let cols = u16::try_from(screen.cols).map_err(|_| format!("cols overflow: {}", screen.cols))?;
        let rows = u16::try_from(screen.rows).map_err(|_| format!("rows overflow: {}", screen.rows))?;
        let row_count = screen.rows;
        let alt_screen = term.active == ActiveScreen::Alternate;
        let cursor = read_cursor_snap(term);
        let colors = read_color_overrides(term);
        let sync_active = !suppress_sync_active && term.modes.get(VtMode::SynchronizedOutput);
        let reverse_video = term.modes.get(VtMode::ReverseColors);

        let st = &mut self.state;
        let need_new_epoch = !st.synced
            || st.cur_dims != (cols, rows)
            || st.cur_alt_screen != alt_screen
            || st.cur_row_ids.len() != row_count;

        if need_new_epoch {
            st.epoch = st.epoch.wrapping_add(1).max(1);
            st.rev = st.rev.wrapping_add(1).max(1);
            st.synced = true;
            st.cur_dims = (cols, rows);
            st.cur_alt_screen = alt_screen;
            st.cur_cursor = cursor;
            st.cur_colors = colors;
            st.cur_sync_active = sync_active;
            st.cur_sync_epoch = sync_epoch;
            st.cur_reverse_video = reverse_video;
            st.cur_row_ids.clear();
            st.cur_row_gen.clear();
            st.cur_row_ids.reserve(row_count);
            st.cur_row_gen.reserve(row_count);
            let mut max_g = st.cur_max_engine_gen;
            for y in 0..row_count {
                let rid = screen.row_id(y);
                let rg = screen.row_gen(y);
                st.cur_row_ids.push(rid);
                st.cur_row_gen.push(rg);
                if rg > max_g {
                    max_g = rg;
                }
            }
            st.cur_max_engine_gen = max_g;
            return Ok(SyncedCells { state: st, term });
        }

        let mut changed = cursor != st.cur_cursor
            || colors != st.cur_colors
            || sync_active != st.cur_sync_active
            || sync_epoch != st.cur_sync_epoch
            || reverse_video != st.cur_reverse_video;

        let mut max_g = st.cur_max_engine_gen;
        for y in 0..row_count {
            let rid = screen.row_id(y);
            let rg = screen.row_gen(y);
            if st.cur_row_ids[y] != rid || st.cur_row_gen[y] != rg {
                st.cur_row_ids[y] = rid;
                st.cur_row_gen[y] = rg;
                changed = true;
            }
            if rg > max_g {
                max_g = rg;
            }
        }
        st.cur_max_engine_gen = max_g;
        st.cur_cursor = cursor;
        st.cur_colors = colors;
        st.cur_sync_active = sync_active;
        st.cur_sync_epoch = sync_epoch;
        st.cur_reverse_video = reverse_video;

        if changed {
            st.rev = st.rev.wrapping_add(1).max(1);
        }

        Ok(SyncedCells { state: st, term })
    }
}

impl SyncedCells<'_, '_> {
    pub fn epoch(&self) -> u64 {
        self.state.epoch
    }

    pub fn rev(&self) -> u64 {
        self.state.rev
    }

    /// Captures a [`CellsBaseline`] describing this synced snapshot (for storing on a subscriber
    /// once its frame has been queued).
    pub fn to_baseline(&self) -> CellsBaseline {
        CellsBaseline {
            epoch: self.state.epoch,
            last_gen: self.state.rev,
            engine_gen: self.state.cur_max_engine_gen,
            row_ids: self.state.cur_row_ids.clone(),
            cursor: self.state.cur_cursor,
            colors: self.state.cur_colors.clone(),
            sync_active: self.state.cur_sync_active,
            reverse_video: self.state.cur_reverse_video,
        }
    }

    /// Encodes a `FULL` `CELLS` frame (`frame_id = 1`, all viewport rows) from this synced state.
    pub fn encode_full(&mut self, seq: u64, uses_sync: bool) -> Result<EncodedCells, String> {
        let (cols, rows) = self.state.cur_dims;
        let screen = self.term.screen();
        let mut enc = FrameEncoder::new();
        let mut wire_rows: Vec<WireRow> = Vec::with_capacity(usize::from(rows));

        for y in 0..rows {
            let rv = screen.viewport_row(usize::from(y));
            wire_rows.push(enc.encode_row_view(self.term, &rv, y));
        }

        let include_colors = !colors_are_default(&self.state.cur_colors);
        let mut flags = cells_flags::FULL;
        if self.state.cur_sync_active {
            flags |= cells_flags::SYNC_ACTIVE;
        }
        if uses_sync {
            flags |= cells_flags::USES_SYNC;
        }
        if self.state.cur_reverse_video {
            flags |= cells_flags::REVERSE_VIDEO;
        }
        if include_colors {
            flags |= cells_flags::HAS_COLORS;
        }
        if !enc.spans.is_empty() {
            flags |= cells_flags::HAS_HYPERLINKS;
        }

        let frame = CellsFrame {
            header: CellsHeader {
                seq,
                frame_id: 1,
                cols,
                rows,
                flags,
                cursor_col: self.state.cur_cursor.col,
                cursor_row: self.state.cur_cursor.row,
                cursor_flags: self.state.cur_cursor.flags,
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: wire_rows.len() as u16,
            },
            scroll: None,
            colors: include_colors.then(|| self.state.cur_colors.clone()),
            styles: enc.styles,
            rows: wire_rows,
            clusters: enc.clusters,
            hyperlinks: (!enc.spans.is_empty()).then_some(WireHyperlinks { uris: enc.uris, spans: enc.spans }),
        };
        let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(FULL): {e}"))?;
        Ok(EncodedCells { is_full: true, body: body.into() })
    }

    /// Encodes the minimal `CELLS` frame bringing `baseline` up to date with this synced snapshot:
    /// - `Ok(None)` when nothing visible changed relative to `baseline` (zero wire bytes),
    /// - `Ok(Some(EncodedCells { is_full: true, .. }))` on epoch mismatch, first sync, or full-screen churn,
    /// - `Ok(Some(EncodedCells { is_full: false, .. }))` for row/scroll/metadata deltas.
    pub fn encode_delta(
        &mut self,
        baseline: &CellsBaseline,
        seq: u64,
        uses_sync: bool,
    ) -> Result<Option<EncodedCells>, String> {
        let (cols, rows) = self.state.cur_dims;
        let row_count = usize::from(rows);

        if baseline.epoch == 0
            || baseline.epoch != self.state.epoch
            || baseline.row_ids.len() != row_count
            || self.state.cur_row_ids.len() != row_count
        {
            return self.encode_full(seq, uses_sync).map(Some);
        }
        if baseline.last_gen >= self.state.rev && !uses_sync {
            return Ok(None);
        }

        let cursor_changed = self.state.cur_cursor != baseline.cursor;
        let colors_changed = self.state.cur_colors != baseline.colors;
        let sync_changed = self.state.cur_sync_active != baseline.sync_active;
        let reverse_changed = self.state.cur_reverse_video != baseline.reverse_video;

        self.state.row_selected.clear();
        self.state.row_selected.resize(row_count, false);

        let mut scroll_shift: Option<ScrollShift> = None;
        let mut emit_full = false;

        if self.state.cur_row_ids == baseline.row_ids {
            // Fast path: no vertical row shifts since `baseline`.
            for y in 0..row_count {
                if self.state.cur_row_gen[y] > baseline.engine_gen {
                    self.state.row_selected[y] = true;
                }
            }
        } else if let Some(scroll) = detect_scroll_shift(&baseline.row_ids, &self.state.cur_row_ids) {
            let mut clean_shifted = 0usize;
            for y in 0..row_count {
                let y_u16 = y as u16;
                if y_u16 >= scroll.top && y_u16 < scroll.bottom {
                    let src = y as i32 - i32::from(scroll.delta);
                    if src >= i32::from(scroll.top) && src < i32::from(scroll.bottom) {
                        let s = src as usize;
                        let unchanged = self.state.cur_row_ids[y] == baseline.row_ids[s]
                            && self.state.cur_row_gen[y] <= baseline.engine_gen;
                        if unchanged {
                            clean_shifted += 1;
                        } else {
                            self.state.row_selected[y] = true;
                        }
                    } else {
                        // Newly vacated slot inside [top, bottom): emit unless cleanly blank.
                        self.state.row_selected[y] = true;
                    }
                } else {
                    let unchanged = self.state.cur_row_ids[y] == baseline.row_ids[y]
                        && self.state.cur_row_gen[y] <= baseline.engine_gen;
                    if !unchanged {
                        self.state.row_selected[y] = true;
                    }
                }
            }
            if clean_shifted > 0 {
                scroll_shift = Some(scroll);
            } else {
                self.state.row_selected.fill(true);
                emit_full = true;
            }
        } else {
            let mut selected_count = 0usize;
            for y in 0..row_count {
                let unchanged = self.state.cur_row_ids[y] == baseline.row_ids[y]
                    && self.state.cur_row_gen[y] <= baseline.engine_gen;
                if !unchanged {
                    self.state.row_selected[y] = true;
                    selected_count += 1;
                }
            }
            if selected_count == row_count {
                emit_full = true;
            }
        }

        let any_row_selected = self.state.row_selected.iter().any(|&b| b);
        if !emit_full
            && scroll_shift.is_none()
            && !any_row_selected
            && !cursor_changed
            && !colors_changed
            && !sync_changed
            && !uses_sync
            && !reverse_changed
        {
            return Ok(None);
        }

        if emit_full {
            return self.encode_full(seq, uses_sync).map(Some);
        }

        // Fast path: 0-row metadata-only delta (cursor / colors / sync / uses_sync / reverse video).
        if !any_row_selected && scroll_shift.is_none() {
            let mut flags = 0u32;
            if self.state.cur_sync_active {
                flags |= cells_flags::SYNC_ACTIVE;
            }
            if uses_sync {
                flags |= cells_flags::USES_SYNC;
            }
            if self.state.cur_reverse_video {
                flags |= cells_flags::REVERSE_VIDEO;
            }
            if colors_changed {
                flags |= cells_flags::HAS_COLORS;
            }
            let frame = CellsFrame {
                header: CellsHeader {
                    seq,
                    frame_id: 2, // placeholder; overwritten per sub by cells_head
                    cols,
                    rows,
                    flags,
                    cursor_col: self.state.cur_cursor.col,
                    cursor_row: self.state.cur_cursor.row,
                    cursor_flags: self.state.cur_cursor.flags,
                    format_ver: CELLS_FORMAT_VER,
                    dirty_row_count: 0,
                },
                scroll: None,
                colors: colors_changed.then(|| self.state.cur_colors.clone()),
                styles: Vec::new(),
                rows: Vec::new(),
                clusters: Vec::new(),
                hyperlinks: None,
            };
            let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(meta delta): {e}"))?;
            return Ok(Some(EncodedCells { is_full: false, body: body.into() }));
        }

        // Encode selected rows via the unified `RowView` walker (`S6`).
        let screen = self.term.screen();
        let mut enc = FrameEncoder::new();
        let mut wire_rows: Vec<WireRow> = Vec::new();

        for y in 0..rows {
            if !self.state.row_selected[usize::from(y)] {
                continue;
            }
            let rv = screen.viewport_row(usize::from(y));
            // On a row freshly vacated to default-blank by HAS_SCROLL, skip encoding completely
            // (zero wire bytes and no unused default style interned into the frame style table).
            let vacated_by_scroll = scroll_shift.is_some_and(|sc| {
                y >= sc.top && y < sc.bottom && {
                    let src = i32::from(y) - i32::from(sc.delta);
                    src < i32::from(sc.top) || src >= i32::from(sc.bottom)
                }
            });
            if vacated_by_scroll && row_is_default_blank(&rv) {
                continue;
            }
            wire_rows.push(enc.encode_row_view(self.term, &rv, y));
        }

        let mut flags = 0u32;
        if self.state.cur_sync_active {
            flags |= cells_flags::SYNC_ACTIVE;
        }
        if uses_sync {
            flags |= cells_flags::USES_SYNC;
        }
        if self.state.cur_reverse_video {
            flags |= cells_flags::REVERSE_VIDEO;
        }
        if colors_changed {
            flags |= cells_flags::HAS_COLORS;
        }
        if !enc.spans.is_empty() {
            flags |= cells_flags::HAS_HYPERLINKS;
        }
        if scroll_shift.is_some() {
            flags |= cells_flags::HAS_SCROLL;
        }

        let frame = CellsFrame {
            header: CellsHeader {
                seq,
                frame_id: 2, // overwritten per sub by cells_head
                cols,
                rows,
                flags,
                cursor_col: self.state.cur_cursor.col,
                cursor_row: self.state.cur_cursor.row,
                cursor_flags: self.state.cur_cursor.flags,
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: wire_rows.len() as u16,
            },
            scroll: scroll_shift,
            colors: colors_changed.then(|| self.state.cur_colors.clone()),
            styles: enc.styles,
            rows: wire_rows,
            clusters: enc.clusters,
            hyperlinks: (!enc.spans.is_empty()).then_some(WireHyperlinks { uris: enc.uris, spans: enc.spans }),
        };
        let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(delta): {e}"))?;
        Ok(Some(EncodedCells { is_full: false, body: body.into() }))
    }
}

/// Encodes a scrollback `Op::View` slice (`FULL | VIEW`, cursor hidden, `frame_id = 1`)
/// covering screen rows `top..top + rows` over the SAME unified [`RowView`] walker (`S6`).
pub fn encode_view_cells(term: &Terminal, seq: u64, top: u32) -> Result<EncodedCells, String> {
    let screen = term.screen();
    let cols = u16::try_from(screen.cols).map_err(|_| format!("cols overflow: {}", screen.cols))?;
    let rows = u16::try_from(screen.rows).map_err(|_| format!("rows overflow: {}", screen.rows))?;
    let total = screen.total_rows() as u32;
    let colors = read_color_overrides(term);
    let reverse_video = term.modes.get(VtMode::ReverseColors);

    let mut enc = FrameEncoder::new();
    let mut wire_rows: Vec<WireRow> = Vec::with_capacity(usize::from(rows));

    for rel_y in 0..rows {
        let screen_y = top.saturating_add(u32::from(rel_y));
        if screen_y >= total {
            break;
        }
        let rv = screen.screen_row(screen_y as usize);
        wire_rows.push(enc.encode_row_view(term, &rv, rel_y));
    }

    let include_colors = !colors_are_default(&colors);
    let mut flags = cells_flags::FULL | cells_flags::VIEW;
    if reverse_video {
        flags |= cells_flags::REVERSE_VIDEO;
    }
    if include_colors {
        flags |= cells_flags::HAS_COLORS;
    }
    if !enc.spans.is_empty() {
        flags |= cells_flags::HAS_HYPERLINKS;
    }

    let cursor_flags = CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
    let frame = CellsFrame {
        header: CellsHeader {
            seq,
            frame_id: 1,
            cols,
            rows,
            flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags,
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: wire_rows.len() as u16,
        },
        scroll: None,
        colors: include_colors.then_some(colors),
        styles: enc.styles,
        rows: wire_rows,
        clusters: enc.clusters,
        hyperlinks: (!enc.spans.is_empty()).then_some(WireHyperlinks { uris: enc.uris, spans: enc.spans }),
    };
    let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(VIEW): {e}"))?;
    Ok(EncodedCells { is_full: true, body: body.into() })
}

// ---------------------------------------------------------------------------
// Unified RowView wire encoder (`S1`, `S2`, `S4`, `S5`, `S6`)
// ---------------------------------------------------------------------------

const UNMAPPED_STYLE: u16 = u16::MAX;

struct FrameEncoder {
    styles: Vec<WireStyle>,
    style_map: HashMap<WireStyle, u16>,
    /// Fast O(1) per-page cache mapping `page_style_id -> frame_style_idx` (`UNMAPPED_STYLE` = unseen).
    cached_page_ptr: usize,
    page_remap: Vec<u16>,
    clusters: Vec<String>,
    cluster_map: HashMap<String, u32>,
    uris: Vec<String>,
    uri_map: HashMap<String, u16>,
    spans: Vec<WireLinkSpan>,
}

impl FrameEncoder {
    fn new() -> Self {
        Self {
            styles: Vec::new(),
            style_map: HashMap::new(),
            cached_page_ptr: 0,
            page_remap: Vec::new(),
            clusters: Vec::new(),
            cluster_map: HashMap::new(),
            uris: Vec::new(),
            uri_map: HashMap::new(),
            spans: Vec::new(),
        }
    }

    #[inline]
    fn intern_wire_style(&mut self, style: WireStyle) -> u16 {
        if let Some(&idx) = self.style_map.get(&style) {
            return idx;
        }
        if self.styles.len() >= usize::from(u16::MAX - 1) {
            return self.style_map.get(&WireStyle::DEFAULT).copied().unwrap_or(0);
        }
        let idx = self.styles.len() as u16;
        self.styles.push(style);
        self.style_map.insert(style, idx);
        idx
    }

    #[inline]
    fn prepare_page_remap(&mut self, row: &RowView<'_>) {
        let ptr = row.page_styles() as *const _ as usize;
        if ptr != self.cached_page_ptr {
            self.cached_page_ptr = ptr;
            let len = row.page_styles().len();
            self.page_remap.clear();
            self.page_remap.resize(len, UNMAPPED_STYLE);
        }
    }

    #[inline]
    fn remap_style(&mut self, row: &RowView<'_>, page_style_id: u16) -> u16 {
        let idx = usize::from(page_style_id);
        if let Some(&mapped) = self.page_remap.get(idx)
            && mapped != UNMAPPED_STYLE
        {
            return mapped;
        }
        let ws = style_to_wire(row.style(page_style_id));
        let frame_idx = self.intern_wire_style(ws);
        if idx < self.page_remap.len() {
            self.page_remap[idx] = frame_idx;
        }
        frame_idx
    }

    fn intern_cluster(&mut self, s: &str) -> u32 {
        if s.is_empty() || s.len() > CELLS_MAX_CLUSTER_BYTES {
            return 0;
        }
        if let Some(&id) = self.cluster_map.get(s) {
            return CELLS_CLUSTER_BASE + id;
        }
        let Ok(id) = u32::try_from(self.clusters.len()) else {
            return 0;
        };
        if id >= u32::MAX - CELLS_CLUSTER_BASE {
            return 0;
        }
        let owned = s.to_owned();
        self.clusters.push(owned.clone());
        self.cluster_map.insert(owned, id);
        CELLS_CLUSTER_BASE + id
    }

    fn intern_uri(&mut self, uri: &str) -> Option<u16> {
        if uri.is_empty() || uri.len() > CELLS_MAX_URI_BYTES {
            return None;
        }
        if let Some(&idx) = self.uri_map.get(uri) {
            return Some(idx);
        }
        let idx = u16::try_from(self.uris.len()).ok()?;
        let owned = uri.to_owned();
        self.uris.push(owned.clone());
        self.uri_map.insert(owned, idx);
        Some(idx)
    }

    /// Unified single-pass `RowView` -> `WireRow` walker used by `FULL`, delta, and `Op::View` (`S6`).
    fn encode_row_view(&mut self, term: &Terminal, row: &RowView<'_>, row_y: u16) -> WireRow {
        let wrapped = row.wrapped();
        let has_links = row.has_hyperlinks();
        let cells = row.cells();
        let cols = cells.len();

        // Trim trailing default-styled empty cells before interning styles so blank rows never
        // intern unnecessary styles. Keep up through any hyperlink span when `has_links` is set.
        let mut live = cols;
        if !wrapped {
            while live > 0 {
                let c = cells[live - 1];
                if c.content == 0
                    && c.style_id == 0
                    && c.wide_tag() == WideTag::Narrow
                    && !(has_links && c.has_hyperlink())
                {
                    live -= 1;
                } else {
                    break;
                }
            }
        }

        if live == 0 {
            return WireRow { row_y, flags: if wrapped { row_flags::SOFT_WRAPPED } else { 0 }, cells: Vec::new() };
        }

        self.prepare_page_remap(row);
        let has_clusters = row.has_clusters();
        let mut out = Vec::with_capacity(live);
        let mut open_span: Option<(u16, u16, u16)> = None;

        for (x, &cell) in cells[..live].iter().enumerate() {
            let style_idx = self.remap_style(row, cell.style_id);
            let wide = cell.wide_tag();
            let width = wide.display_width();
            let content = if wide == WideTag::WideTail || wide == WideTag::WideSpacerHead {
                0
            } else if has_clusters && cell.content >= CLUSTER_BASE {
                row.cluster(cell.content).map_or(0, |cl| self.intern_cluster(cl))
            } else {
                cell.content
            };
            out.push(WireCell { content, style_idx, width });

            if has_links {
                let uri_idx = if cell.has_hyperlink() {
                    let lid = row.hyperlink_id(x);
                    term.hyperlink_uri(lid).and_then(|u| self.intern_uri(u))
                } else {
                    None
                };
                push_link_cell(row_y, x as u16, uri_idx, &mut open_span, &mut self.spans);
            }
        }

        if has_links {
            flush_link_span(row_y, &mut open_span, &mut self.spans);
        }

        WireRow { row_y, flags: if wrapped { row_flags::SOFT_WRAPPED } else { 0 }, cells: out }
    }
}

#[inline]
fn row_is_default_blank(row: &RowView<'_>) -> bool {
    if row.wrapped() || row.has_hyperlinks() {
        return false;
    }
    row.cells().iter().all(|c| c.content == 0 && c.style_id == 0 && c.wide_tag() == WideTag::Narrow)
}

#[inline]
fn convert_color(c: StyleColor) -> ColorSpec {
    match c {
        StyleColor::None => ColorSpec::Default,
        StyleColor::Palette(i) => ColorSpec::Palette(i),
        StyleColor::Rgb(rgb) => ColorSpec::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

/// Direct `S2` wire style conversion: `Style::wire_attrs()` bit positions match
/// `g3d_wire::cells::cell_attrs::*` bit-for-bit (pinned by compile-time `const` assertions above).
#[inline]
fn style_to_wire(s: Style) -> WireStyle {
    if s.is_default() {
        return WireStyle::DEFAULT;
    }
    let attrs = s.wire_attrs();
    let ul =
        if (attrs & cell_attrs::UNDERLINE_COLOR) != 0 { convert_color(s.underline_color) } else { ColorSpec::Default };
    WireStyle { fg: convert_color(s.fg_color), bg: convert_color(s.bg_color), ul, attrs }
}

fn read_cursor_snap(term: &Terminal) -> CursorSnap {
    let screen = term.screen();
    let col = screen.cursor.x.min(screen.cols.saturating_sub(1)) as u16;
    let row = screen.cursor.y.min(screen.rows.saturating_sub(1)) as u16;
    let visible = term.modes.get(VtMode::CursorVisible);
    let blinking = term.modes.get(VtMode::CursorBlinking);
    let wide_tail = screen
        .viewport_row(usize::from(row))
        .cells()
        .get(usize::from(col))
        .is_some_and(|c| c.wide_tag() == WideTag::WideTail);
    let shape = match term.cursor_style {
        CursorStyle::Default | CursorStyle::BlinkingBlock | CursorStyle::SteadyBlock => WireCursorShape::Block,
        CursorStyle::BlinkingUnderline | CursorStyle::SteadyUnderline => WireCursorShape::Underline,
        CursorStyle::BlinkingBar | CursorStyle::SteadyBar => WireCursorShape::Bar,
    };
    let flags = CellsHeader::pack_cursor_flags(visible, blinking, wide_tail, shape, false);
    CursorSnap { col, row, flags }
}

fn read_color_overrides(term: &Terminal) -> ColorOverrides {
    let fg = if term.default_fg != term.base_fg {
        ColorSpec::Rgb(term.default_fg.r, term.default_fg.g, term.default_fg.b)
    } else {
        ColorSpec::Default
    };
    let bg = if term.default_bg != term.base_bg {
        ColorSpec::Rgb(term.default_bg.r, term.default_bg.g, term.default_bg.b)
    } else {
        ColorSpec::Default
    };
    let cursor = match term.cursor_color {
        Some(c) if Some(c) != term.base_cursor => ColorSpec::Rgb(c.r, c.g, c.b),
        _ => ColorSpec::Default,
    };
    let mut palette = Vec::new();
    for i in 0..256usize {
        if term.palette[i] != term.base_palette[i] {
            let c = term.palette[i];
            palette.push(PaletteOverride { idx: i as u8, r: c.r, g: c.g, b: c.b });
        }
    }
    ColorOverrides { fg, bg, cursor, palette }
}

fn colors_are_default(c: &ColorOverrides) -> bool {
    c.fg == ColorSpec::Default && c.bg == ColorSpec::Default && c.cursor == ColorSpec::Default && c.palette.is_empty()
}

fn push_link_cell(
    row: u16,
    col: u16,
    uri_idx: Option<u16>,
    open: &mut Option<(u16, u16, u16)>,
    spans: &mut Vec<WireLinkSpan>,
) {
    match (uri_idx, *open) {
        (Some(uid), Some((start, end, prev_uid))) if prev_uid == uid && end == col => {
            *open = Some((start, col + 1, uid));
        }
        (Some(uid), Some((start, end, prev_uid))) => {
            spans.push(WireLinkSpan { row, start_col: start, end_col: end, uri_idx: prev_uid });
            *open = Some((col, col + 1, uid));
        }
        (Some(uid), None) => {
            *open = Some((col, col + 1, uid));
        }
        (None, Some((start, end, prev_uid))) => {
            spans.push(WireLinkSpan { row, start_col: start, end_col: end, uri_idx: prev_uid });
            *open = None;
        }
        (None, None) => {}
    }
}

fn flush_link_span(row: u16, open: &mut Option<(u16, u16, u16)>, spans: &mut Vec<WireLinkSpan>) {
    if let Some((start, end, uid)) = open.take() {
        spans.push(WireLinkSpan { row, start_col: start, end_col: end, uri_idx: uid });
    }
}

/// Detects the largest contiguous vertical shift of monotonic `row_id`s between `prev` and `cur`.
/// Returns `Some(ScrollShift { top, bottom, delta })` with `delta != 0` and
/// `|delta| < bottom - top` when at least one row shifts cleanly.
pub(crate) fn detect_scroll_shift(prev: &[u64], cur: &[u64]) -> Option<ScrollShift> {
    let rows = prev.len();
    if rows < 2 || cur.len() != rows {
        return None;
    }

    // Fast path: full-screen scroll up by 1 (the dominant log/flood case).
    if let Some(shift) = eval_displacement(prev, cur, -1)
        && shift.matches + 1 == rows
    {
        return Some(shift.scroll);
    }

    let mut prev_pos: HashMap<u64, u16> = HashMap::with_capacity(rows);
    for (py, &id) in prev.iter().enumerate() {
        prev_pos.insert(id, py as u16);
    }

    let mut counts: HashMap<i16, usize> = HashMap::new();
    for (cy, id) in cur.iter().enumerate() {
        if let Some(&py) = prev_pos.get(id) {
            let d = cy as i32 - i32::from(py);
            if d != 0
                && let Ok(di) = i16::try_from(d)
            {
                *counts.entry(di).or_insert(0) += 1;
            }
        }
    }

    let mut best: Option<ShiftCandidate> = None;
    for (delta, _count) in counts {
        if let Some(cand) = eval_displacement(prev, cur, delta)
            && best.as_ref().is_none_or(|b| cand.matches > b.matches)
        {
            best = Some(cand);
        }
    }
    best.map(|c| c.scroll)
}

struct ShiftCandidate {
    scroll: ScrollShift,
    matches: usize,
}

fn eval_displacement(prev: &[u64], cur: &[u64], delta: i16) -> Option<ShiftCandidate> {
    let rows = prev.len();
    if delta == 0 {
        return None;
    }
    let k = usize::from(delta.unsigned_abs());
    if k >= rows {
        return None;
    }

    let (scan_start, scan_end) = if delta < 0 { (0, rows - k) } else { (k, rows) };
    let mut best_start = 0usize;
    let mut best_len = 0usize;
    let mut cur_start = scan_start;
    let mut cur_len = 0usize;

    for (y, &cur_id) in cur.iter().enumerate().take(scan_end).skip(scan_start) {
        let src = (y as i32 - i32::from(delta)) as usize;
        if cur_id == prev[src] {
            if cur_len == 0 {
                cur_start = y;
            }
            cur_len += 1;
            if cur_len > best_len {
                best_start = cur_start;
                best_len = cur_len;
            }
        } else {
            cur_len = 0;
        }
    }

    if best_len == 0 {
        return None;
    }

    let (top, bottom) = if delta < 0 {
        (best_start as u16, (best_start + best_len + k) as u16)
    } else {
        ((best_start - k) as u16, (best_start + best_len) as u16)
    };
    if top >= bottom || usize::from(bottom) > rows || delta.unsigned_abs() >= (bottom - top) {
        return None;
    }
    Some(ShiftCandidate { scroll: ScrollShift { top, bottom, delta }, matches: best_len })
}

#[cfg(test)]
mod tests {
    use super::*;
    use g3d_vt::Stream;
    use g3d_wire::cells::{decode_cells, encode_cells_payload};

    struct TestTerm {
        term: Terminal,
        stream: Stream,
    }

    impl TestTerm {
        fn new(cols: u16, rows: u16) -> Self {
            Self { term: Terminal::new(usize::from(cols), usize::from(rows)), stream: Stream::new() }
        }

        fn vt_write(&mut self, bytes: &[u8]) {
            self.stream.process(bytes, &mut self.term);
        }
    }

    fn sync_full(tracker: &mut CellsTracker, term: &TestTerm, seq: u64, base: &mut CellsBaseline) -> EncodedCells {
        let mut synced = tracker.sync(&term.term, false, 0).unwrap();
        let enc = synced.encode_full(seq, false).unwrap();
        *base = synced.to_baseline();
        enc
    }

    fn sync_delta(
        tracker: &mut CellsTracker,
        term: &TestTerm,
        seq: u64,
        base: &mut CellsBaseline,
    ) -> Option<EncodedCells> {
        let mut synced = tracker.sync(&term.term, false, 0).unwrap();
        let enc = synced.encode_delta(base, seq, false).unwrap();
        *base = synced.to_baseline();
        enc
    }

    fn decode_body(seq: u64, frame_id: u64, body: &[u8]) -> CellsFrame {
        let mut p = Vec::with_capacity(16 + body.len());
        p.extend_from_slice(&seq.to_le_bytes());
        p.extend_from_slice(&frame_id.to_le_bytes());
        p.extend_from_slice(body);
        decode_cells(&p).unwrap()
    }

    fn row_ascii(frame: &CellsFrame, y: u16) -> Option<String> {
        frame.rows.iter().find(|r| r.row_y == y).map(|r| {
            r.cells.iter().filter_map(|c| if c.content == 0 { None } else { char::from_u32(c.content) }).collect()
        })
    }

    fn apply_frame_text(frame: &CellsFrame, scr: &mut Vec<String>) {
        if frame.header.is_full() {
            scr.resize(usize::from(frame.header.rows), String::new());
            for s in scr.iter_mut() {
                s.clear();
            }
        }
        if let Some(sc) = frame.scroll {
            let (top, bot) = (usize::from(sc.top), usize::from(sc.bottom));
            let k = usize::from(sc.delta.unsigned_abs());
            if sc.delta < 0 {
                for y in top..bot - k {
                    scr[y] = scr[y + k].clone();
                }
                for s in &mut scr[bot - k..bot] {
                    s.clear();
                }
            } else {
                for y in (top + k..bot).rev() {
                    scr[y] = scr[y - k].clone();
                }
                for s in &mut scr[top..top + k] {
                    s.clear();
                }
            }
        }
        for row in &frame.rows {
            scr[usize::from(row.row_y)] = row
                .cells
                .iter()
                .filter_map(|c| if c.content == 0 { None } else { char::from_u32(c.content) })
                .collect();
        }
    }

    #[test]
    fn tracker_emits_full_then_scroll_delta_and_meta_delta() {
        let mut term = TestTerm::new(20, 6);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();

        term.vt_write(b"line0\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5");
        let full = sync_full(&mut tracker, &term, 100, &mut base);
        assert!(full.is_full);
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u64.to_le_bytes());
        payload.extend_from_slice(&1u64.to_le_bytes());
        payload.extend_from_slice(&full.body);
        let decoded = decode_cells(&payload).unwrap();
        assert!(decoded.header.is_full());
        assert_eq!(decoded.rows.len(), 6);

        // No output -> None (zero wire bytes).
        assert!(sync_delta(&mut tracker, &term, 100, &mut base).is_none());

        // Write to bottom row then scroll up by 1: MUST emit HAS_SCROLL AND include row 4
        // (modified in place before scrolling) AND row 5 (new bottom line).
        term.vt_write(b"!\r\nline6");
        let delta = sync_delta(&mut tracker, &term, 110, &mut base).expect("delta frame");
        assert!(!delta.is_full);
        let d = decode_body(110, 2, &delta.body);
        assert_eq!(d.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
        let dirty_ys: Vec<u16> = d.rows.iter().map(|r| r.row_y).collect();
        assert_eq!(dirty_ys, vec![4, 5], "row 4 edited in-place before scroll + new row 5");
        let row4: String = d.rows[0].cells.iter().filter_map(|c| char::from_u32(c.content)).collect();
        assert_eq!(row4, "line5!");

        // Pure scroll without modifying previous bottom row: only row 5 dirty.
        term.vt_write(b"\r\nline7");
        let delta2 = sync_delta(&mut tracker, &term, 120, &mut base).expect("delta2");
        let d2 = decode_body(120, 3, &delta2.body);
        assert_eq!(d2.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
        let dirty_ys2: Vec<u16> = d2.rows.iter().map(|r| r.row_y).collect();
        assert!(dirty_ys2.contains(&5), "new bottom row must be dirty: {dirty_ys2:?}");
        for skipped in 0..4u16 {
            assert!(!dirty_ys2.contains(&skipped), "scrolled row {skipped} must be skipped: {dirty_ys2:?}");
        }

        // DECSET 2026 toggle -> 0-row delta with SYNC_ACTIVE.
        term.vt_write(b"\x1b[?2026h");
        let sync_delta_f = sync_delta(&mut tracker, &term, 128, &mut base).expect("sync delta");
        assert!(!sync_delta_f.is_full);
        let sd = decode_body(128, 4, &sync_delta_f.body);
        assert!(sd.header.is_sync_active());
        assert!(sd.rows.is_empty());

        // OSC 10 fg color override -> 0-row delta with HAS_COLORS.
        term.vt_write(b"\x1b]10;#112233\x07");
        let col_delta = sync_delta(&mut tracker, &term, 140, &mut base).expect("color delta");
        let cd = decode_body(140, 5, &col_delta.body);
        assert_eq!(cd.colors.as_ref().unwrap().fg, ColorSpec::Rgb(0x11, 0x22, 0x33));
        assert!(cd.rows.is_empty());

        // Hidden cursor (DECTCEM ?25l) preserves its real viewport position on live frames.
        term.vt_write(b"\x1b[?25l");
        let cur_delta = sync_delta(&mut tracker, &term, 146, &mut base).expect("hidden cursor delta");
        let hd = decode_body(146, 6, &cur_delta.body);
        assert!(!hd.header.cursor_visible());
        assert_eq!((hd.header.cursor_col, hd.header.cursor_row), (5, 5));

        // View scrollback slice at top = 0 (contains "line0").
        let view = encode_view_cells(&term.term, 140, 0).unwrap();
        assert!(view.is_full);
        let mut vpayload = Vec::new();
        vpayload.extend_from_slice(&140u64.to_le_bytes());
        vpayload.extend_from_slice(&1u64.to_le_bytes());
        vpayload.extend_from_slice(&view.body);
        let vd = decode_cells(&vpayload).unwrap();
        assert!(vd.header.is_full() && vd.header.is_view());
        assert!(!vd.header.cursor_visible());
        let vrow0: String = vd.rows[0].cells.iter().filter_map(|c| char::from_u32(c.content)).collect();
        assert_eq!(vrow0, "line0");
        assert_eq!(encode_cells_payload(&vd).unwrap(), vpayload);
    }

    #[test]
    fn second_subscriber_mid_stream_preserves_existing_delta_baseline() {
        let mut term = TestTerm::new(20, 4);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base1 = CellsBaseline::default();
        let mut base2 = CellsBaseline::default();
        term.vt_write(b"row0\r\nrow1\r\nrow2");
        let f1 = sync_full(&mut tracker, &term, 10, &mut base1);
        assert!(f1.is_full);

        term.vt_write(b"\x1b[2;1HEDIT");
        let f2 = sync_full(&mut tracker, &term, 20, &mut base2);
        assert!(f2.is_full);
        let d2 = decode_body(20, 1, &f2.body);
        assert_eq!(row_ascii(&d2, 0).as_deref(), Some("row0"));
        assert_eq!(row_ascii(&d2, 1).as_deref(), Some("EDIT"));
        assert_eq!(row_ascii(&d2, 2).as_deref(), Some("row2"));

        let delta1 = sync_delta(&mut tracker, &term, 20, &mut base1).expect("base1 delta");
        assert!(!delta1.is_full);
        let dd = decode_body(20, 2, &delta1.body);
        let ys: Vec<u16> = dd.rows.iter().map(|r| r.row_y).collect();
        assert!(ys.contains(&1), "edited row 1 must be present: {ys:?}");
        assert!(!ys.contains(&0) && !ys.contains(&3), "untouched rows 0 and 3 must be skipped: {ys:?}");
        assert_eq!(row_ascii(&dd, 1).as_deref(), Some("EDIT"));
    }

    #[test]
    fn fast_and_slow_subscribers_share_one_tracker_across_edits_and_scrolls() {
        let mut term = TestTerm::new(24, 6);
        let mut tracker = CellsTracker::new().unwrap();
        let mut scr_a = vec![String::new(); 6];
        let mut scr_b = vec![String::new(); 6];

        term.vt_write(b"R0\r\nR1\r\nR2\r\nR3\r\nR4\r\nR5");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term.term, false, 0).unwrap();
            let f = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            let decoded = decode_body(1, 1, &f.body);
            apply_frame_text(&decoded, &mut scr_a);
            apply_frame_text(&decoded, &mut scr_b);
            (ba, bb)
        };

        term.vt_write(b"\x1b[3;1HR2_MOD");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A step 1");
        assert!(!fa1.is_full);
        apply_frame_text(&decode_body(2, 2, &fa1.body), &mut scr_a);
        assert_eq!(scr_a[2], "R2_MOD");
        assert!(tracker.has_pending_for(&base_b));

        term.vt_write(b"\x1b[6;3H_TAIL\r\nR6");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A step 2");
        apply_frame_text(&decode_body(3, 3, &fa2.body), &mut scr_a);

        term.vt_write(b"\r\nR7\x1b]10;#445566\x07\x1b[?5h");
        let fa3 = sync_delta(&mut tracker, &term, 4, &mut base_a).expect("A step 3");
        apply_frame_text(&decode_body(4, 4, &fa3.body), &mut scr_a);
        assert_eq!(scr_a, vec!["R2_MOD", "R3", "R4", "R5_TAIL", "R6", "R7"]);

        let fb = sync_delta(&mut tracker, &term, 4, &mut base_b).expect("B catch-up delta");
        assert!(!fb.is_full, "B should catch up with a scroll delta");
        let db = decode_body(4, 2, &fb.body);
        assert_eq!(db.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));
        assert!(db.header.is_reverse_video());
        assert_eq!(db.colors.as_ref().unwrap().fg, ColorSpec::Rgb(0x44, 0x55, 0x66));
        let ys_b: Vec<u16> = db.rows.iter().map(|r| r.row_y).collect();
        assert!(ys_b.contains(&0), "row 0 (R2_MOD) must be resent to B: {ys_b:?}");
        assert!(ys_b.contains(&3), "row 3 (R5_TAIL) must be resent to B: {ys_b:?}");
        assert!(ys_b.contains(&4) && ys_b.contains(&5), "vacated rows 4,5 must be sent: {ys_b:?}");
        assert!(!ys_b.contains(&1) && !ys_b.contains(&2), "clean shifted rows 1,2 skipped: {ys_b:?}");
        apply_frame_text(&db, &mut scr_b);
        assert_eq!(scr_b, scr_a, "slow viewer B must converge bit-exact to fast viewer A");
    }

    #[test]
    fn cancelling_meta_changes_between_slow_viewer_frames_emit_none() {
        let mut term = TestTerm::new(20, 4);
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"hello");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term.term, false, 0).unwrap();
            let _ = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            (ba, bb)
        };

        term.vt_write(b"\x1b[?5h");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A reverse on");
        assert!(decode_body(2, 2, &fa1.body).header.is_reverse_video());
        term.vt_write(b"\x1b[?5l");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A reverse off");
        assert!(!decode_body(3, 3, &fa2.body).header.is_reverse_video());

        assert!(sync_delta(&mut tracker, &term, 3, &mut base_b).is_none());
    }

    #[test]
    fn dirty_full_partial_selection_emits_only_changed_row_plus_colors() {
        let mut term = TestTerm::new(20, 5);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(b"r0\r\nr1\r\nr2\r\nr3\r\nr4");
        let _ = sync_full(&mut tracker, &term, 1, &mut base);

        term.vt_write(b"\x1b]4;1;#aa2233\x07\x1b[3;1HCHANGED");
        let delta = sync_delta(&mut tracker, &term, 2, &mut base).expect("delta");
        assert!(!delta.is_full, "OSC 4 + 1 row edit should stay a delta, not FULL");
        let dd = decode_body(2, 2, &delta.body);
        assert!(dd.scroll.is_none());
        assert_eq!(dd.colors.as_ref().unwrap().palette, vec![PaletteOverride { idx: 1, r: 0xaa, g: 0x22, b: 0x33 }]);
        let ys: Vec<u16> = dd.rows.iter().map(|r| r.row_y).collect();
        assert!(ys.contains(&2), "edited row 2 must be present: {ys:?}");
        assert!(
            !ys.contains(&0) && !ys.contains(&1) && !ys.contains(&3),
            "untouched rows 0, 1, 3 must be skipped: {ys:?}"
        );
        assert_eq!(row_ascii(&dd, 2).as_deref(), Some("CHANGED"));
    }

    #[test]
    fn top_anchored_scroll_region_with_status_line_updates_accurately() {
        let mut term = TestTerm::new(20, 5);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(b"\x1b[5;1HSTATUS\x1b[1;4r\x1b[1;1HA\r\nB\r\nC\r\nD");
        let full = sync_full(&mut tracker, &term, 1, &mut base);
        let mut screen = vec![String::new(); 5];
        apply_frame_text(&decode_body(1, 1, &full.body), &mut screen);
        assert_eq!(screen, vec!["A", "B", "C", "D", "STATUS"]);

        for (step, line) in [(2u64, "E"), (3, "F"), (4, "G")] {
            term.vt_write(format!("\r\n{line}").as_bytes());
            let enc = sync_delta(&mut tracker, &term, step, &mut base).expect("frame");
            let frame = decode_body(step, if enc.is_full { 1 } else { step }, &enc.body);
            apply_frame_text(&frame, &mut screen);
        }
        assert_eq!(screen, vec!["D", "E", "F", "G", "STATUS"]);
    }

    #[test]
    fn invalidate_forces_full_recovery_and_blank_scroll_omits_unused_styles() {
        let mut term = TestTerm::new(20, 4);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(b"a\r\nb\r\nc\r\nd");
        let _ = sync_full(&mut tracker, &term, 1, &mut base);

        term.vt_write(b"\r\n");
        let delta = sync_delta(&mut tracker, &term, 2, &mut base).expect("scroll delta");
        let dd = decode_body(2, 2, &delta.body);
        if dd.rows.is_empty() {
            assert!(dd.styles.is_empty(), "0-row scroll delta should not carry unused styles");
        }

        tracker.invalidate();
        term.vt_write(b"X");
        let recovered = sync_delta(&mut tracker, &term, 3, &mut base).expect("recovered FULL");
        assert!(recovered.is_full, "invalidate() must force next flush to emit FULL");
        let rd = decode_body(3, 1, &recovered.body);
        assert_eq!(row_ascii(&rd, 3).as_deref(), Some("X"));
    }

    #[test]
    fn alt_screen_round_trip_while_slow_viewer_is_paused_bumps_epoch_and_recovers_full() {
        let mut term = TestTerm::new(20, 4);
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"PRIMARY");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term.term, false, 0).unwrap();
            let _ = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            (ba, bb)
        };
        let ep1 = base_b.epoch();

        term.vt_write(b"\x1b[?1049hALT_VIEW");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A alt FULL");
        assert!(fa1.is_full);
        assert_eq!(row_ascii(&decode_body(2, 1, &fa1.body), 0).as_deref(), Some("ALT_VIEW"));

        term.vt_write(b"\x1b[?1049l_BACK");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A primary FULL");
        assert!(fa2.is_full);
        assert_eq!(base_a.epoch(), ep1 + 2);

        let fb = sync_delta(&mut tracker, &term, 3, &mut base_b).expect("B recovered FULL");
        assert!(fb.is_full, "epoch mismatch must force FULL for slow viewer B");
        assert_eq!(row_ascii(&decode_body(3, 1, &fb.body), 0).as_deref(), Some("PRIMARY_BACK"));
        assert_eq!(base_b.epoch(), base_a.epoch());
    }

    #[test]
    fn uses_sync_is_per_episode_across_meta_delta_row_delta_full_and_view() {
        let mut term = TestTerm::new(20, 4);
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"LINE0\r\nLINE1\r\nLINE2\r\nLINE3\r\nLINE4");
        let (f0, mut base) = {
            let mut synced = tracker.sync(&term.term, false, 0).unwrap();
            let enc = synced.encode_full(1, false).unwrap();
            (decode_body(1, 1, &enc.body), synced.to_baseline())
        };
        assert!(!f0.header.uses_sync());

        let f1 = {
            let mut synced = tracker.sync(&term.term, false, 1).unwrap();
            let enc = synced.encode_delta(&base, 2, true).unwrap().expect("uses_sync meta delta");
            base = synced.to_baseline();
            decode_body(2, 2, &enc.body)
        };
        assert!(!f1.header.is_full() && f1.rows.is_empty());
        assert!(f1.header.uses_sync());

        term.vt_write(b"X");
        let f2 = {
            let mut synced = tracker.sync(&term.term, false, 1).unwrap();
            let enc = synced.encode_delta(&base, 3, false).unwrap().expect("row delta");
            decode_body(3, 3, &enc.body)
        };
        assert!(!f2.header.is_full() && !f2.rows.is_empty() && !f2.header.uses_sync());

        let f3 = {
            let mut synced = tracker.sync(&term.term, false, 1).unwrap();
            decode_body(4, 1, &synced.encode_full(4, false).unwrap().body)
        };
        assert!(f3.header.is_full() && !f3.header.uses_sync());

        let f4 = {
            let mut synced = tracker.sync(&term.term, false, 2).unwrap();
            decode_body(5, 1, &synced.encode_full(5, true).unwrap().body)
        };
        assert!(f4.header.is_full() && f4.header.uses_sync());

        let v = encode_view_cells(&term.term, 6, 0).unwrap();
        let vd = decode_body(6, 1, &v.body);
        assert!(vd.header.is_full() && vd.header.is_view() && !vd.header.uses_sync());
    }

    /// Release extraction benchmark (run with `--release -- --ignored --nocapture`):
    /// measures `CellsTracker::sync` + `encode_delta` on 120x40 unchanged / 1-row / 40-row screens.
    #[test]
    #[ignore]
    fn bench_extract_cells() {
        use std::fmt::Write as _;
        use std::hint::black_box;
        use std::time::{Duration, Instant};

        const COLS: u16 = 120;
        const ROWS: u16 = 40;
        let styled_screen = |variant: u32| -> Vec<u8> {
            let mut buf = String::new();
            buf.push_str("\x1b[H");
            for row in 1..=ROWS {
                let fg = 16 + ((u32::from(row) * 7 + variant * 13) % 216);
                let bg = 232 + ((u32::from(row) + variant) % 12);
                let ch = char::from_u32(u32::from(b'a') + ((u32::from(row) + variant) % 26)).unwrap();
                let _ = write!(buf, "\x1b[{row};1H\x1b[1;38;5;{fg};48;5;{bg}m[{row:02}:{variant:04}]\x1b[0m ");
                for col in 0..108 {
                    buf.push(if col % 12 == 0 { ch.to_ascii_uppercase() } else { ch });
                }
            }
            buf.into_bytes()
        };

        let mut term = TestTerm::new(COLS, ROWS);
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(&styled_screen(0));
        black_box(sync_full(&mut tracker, &term, 1, &mut base));

        let mut best = Duration::MAX;
        for _ in 0..20 {
            let t0 = Instant::now();
            for i in 0..1000u64 {
                black_box(sync_delta(&mut tracker, &term, 10 + i, &mut base));
            }
            best = best.min(t0.elapsed());
        }
        println!("extract unchanged: {:.2} us/call", best.as_nanos() as f64 / 1000.0 / 1000.0);

        let row_a = b"\x1b[20;1H\x1b[1;38;2;240;180;80m[ROW-20-A]\x1b[0m updated single terminal line with fresh text AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let row_b = b"\x1b[20;1H\x1b[1;38;2;80;200;240m[ROW-20-B]\x1b[0m updated single terminal line with fresh text BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        let mut best = Duration::MAX;
        for tr in 0..25u32 {
            let mut d = Duration::ZERO;
            for i in 0..200u32 {
                term.vt_write(if (tr + i) % 2 == 0 { row_a } else { row_b });
                let t0 = Instant::now();
                black_box(sync_delta(&mut tracker, &term, u64::from(tr * 200 + i), &mut base));
                d += t0.elapsed();
            }
            best = best.min(d);
        }
        println!("extract one_row:   {:.2} us/call", best.as_nanos() as f64 / 200.0 / 1000.0);

        let (s1, s2) = (styled_screen(1), styled_screen(2));
        let mut best = Duration::MAX;
        for tr in 0..25u32 {
            let mut d = Duration::ZERO;
            for i in 0..40u32 {
                term.vt_write(if (tr + i) % 2 == 0 { &s1 } else { &s2 });
                let t0 = Instant::now();
                black_box(sync_delta(&mut tracker, &term, u64::from(tr * 40 + i), &mut base));
                d += t0.elapsed();
            }
            best = best.min(d);
        }
        println!("extract full_40r:  {:.2} us/call", best.as_nanos() as f64 / 40.0 / 1000.0);
    }
}
