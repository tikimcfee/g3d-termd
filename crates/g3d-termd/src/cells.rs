//! Protocol 1.11/1.14/1.15 `CELLS` (`0x86`) snapshot and delta encoder for `Owner`.
//!
//! Reads visible cells from `libghostty-vt`'s `RenderState` (for live screens) and
//! `GridRef` (for scrollback `Op::View`), maintaining a single per-terminal change record
//! (monotonic screen `epoch`, `rev`, and per-row `row_gen` updated once per `RenderState::update`
//! and `Snapshot::clean`) so multiple `Mode::Cells` subscribers at different ack/frame rates
//! each compute exact deltas against their own small [`CellsBaseline`] without clearing each
//! other's dirty rows.

use g3d_wire::cells::{
    CELLS_CLUSTER_BASE, CELLS_FORMAT_VER, CELLS_MAX_CLUSTER_BYTES, CELLS_MAX_URI_BYTES, CellsFrame, CellsHeader,
    ColorOverrides, ColorSpec, PaletteOverride, ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan,
    WireRow, WireStyle, cell_attrs, cells_flags, encode_cells_body, row_flags,
};
use libghostty_vt::Terminal;
use libghostty_vt::grid_ref::GridRef;
use libghostty_vt::mode::Mode as VtMode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowId, RowIterator};
use libghostty_vt::screen::cell::{Codepoint, ContentTag, HasHyperlink, HasStyling, HasText, Wide};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen};
use libghostty_vt::style::{Style, StyleColor, Underline};
use std::collections::HashMap;
use std::sync::Arc;

type Term = Terminal<'static, 'static>;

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
/// subscriber, so [`CellsTracker`] can diff against each subscriber independently from a
/// single `RenderState` and per-row generation table on `Owner`.
#[derive(Clone, Debug, Default)]
pub struct CellsBaseline {
    /// `0` when unsynced / invalidated / lagging / suspended / viewing scrollback (next live
    /// frame must be `FULL`).
    epoch: u64,
    /// `CellsTracker` revision at which this baseline was captured.
    last_gen: u64,
    row_ids: Vec<RowId>,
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
    row_iter: RowIterator<'static>,
    cell_iter: CellIterator<'static>,
    synced: bool,
    /// Increments on initial sync, dimension change, alt-screen switch, or after `invalidate()`.
    epoch: u64,
    /// Monotonic revision of the terminal's visible screen state; advances only when a `sync()`
    /// observes a row mutation, row shift, cursor move/style change, color override change, or
    /// `SYNC_OUTPUT`/`REVERSE_COLORS` toggle.
    rev: u64,
    cur_dims: (u16, u16),
    cur_alt_screen: bool,
    cur_row_ids: Vec<RowId>,
    /// Generation at which each visible row's content (cells, soft-wrap, hyperlinks) last changed.
    /// Carried across clean vertical scroll shifts so a slow subscriber still detects rows edited
    /// in place before scrolling.
    cur_row_gen: Vec<u64>,
    cur_wrapped: Vec<bool>,
    cur_has_hyperlink: Vec<bool>,
    cur_cursor: CursorSnap,
    cur_colors: ColorOverrides,
    cur_sync_active: bool,
    cur_sync_epoch: u64,
    cur_reverse_video: bool,
    // Reusable scratch buffers to keep steady-state syncs and deltas low-allocation.
    pre_dirty: Vec<bool>,
    next_row_ids: Vec<RowId>,
    next_row_gen: Vec<u64>,
    next_wrapped: Vec<bool>,
    next_has_hyperlink: Vec<bool>,
    next_row_dirty: Vec<bool>,
    prev_pos: HashMap<RowId, Option<usize>>,
    row_selected: Vec<bool>,
    grapheme_buf: String,
    uri_buf: Vec<u8>,
}

/// Reusable per-terminal `RenderState` and single per-row generation change record for
/// `Mode::Cells` subscribers. Allocated lazily on `Owner` only when a `Mode::Cells` subscription
/// exists.
pub struct CellsTracker {
    render_state: RenderState<'static>,
    state: TrackerState,
}

/// A live `RenderState` snapshot synchronized once with `term` and cleaned.
///
/// Multiple subscribers with different [`CellsBaseline`]s can encode their respective `FULL` or
/// delta `CELLS` frames from this single snapshot without re-running `RenderState::update`.
pub struct SyncedCells<'a, 't> {
    snapshot: libghostty_vt::render::Snapshot<'static, 'a>,
    state: &'a mut TrackerState,
    term: &'t Term,
}

impl CellsTracker {
    pub fn new() -> Result<Self, String> {
        let render_state = RenderState::new().map_err(|e| format!("RenderState::new: {e}"))?;
        let row_iter = RowIterator::new().map_err(|e| format!("RowIterator::new: {e}"))?;
        let cell_iter = CellIterator::new().map_err(|e| format!("CellIterator::new: {e}"))?;
        Ok(Self {
            render_state,
            state: TrackerState {
                row_iter,
                cell_iter,
                synced: false,
                epoch: 0,
                rev: 0,
                cur_dims: (0, 0),
                cur_alt_screen: false,
                cur_row_ids: Vec::new(),
                cur_row_gen: Vec::new(),
                cur_wrapped: Vec::new(),
                cur_has_hyperlink: Vec::new(),
                cur_cursor: CursorSnap::default(),
                cur_colors: ColorOverrides::default(),
                cur_sync_active: false,
                cur_sync_epoch: 0,
                cur_reverse_video: false,
                pre_dirty: Vec::new(),
                next_row_ids: Vec::new(),
                next_row_gen: Vec::new(),
                next_wrapped: Vec::new(),
                next_has_hyperlink: Vec::new(),
                next_row_dirty: Vec::new(),
                prev_pos: HashMap::new(),
                row_selected: Vec::new(),
                grapheme_buf: String::new(),
                uri_buf: Vec::with_capacity(256),
            },
        })
    }

    /// Marks the cached `RenderState` stale (e.g. after a resize, encode error, or when no live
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

    /// Drains `term`'s dirty state into the single per-row generation table once
    /// (`RenderState::update` and `Snapshot::clean`), returning a [`SyncedCells`] view that can
    /// encode any number of per-subscriber `FULL` or delta frames without touching libghostty's
    /// dirty bits again.
    ///
    /// When `suppress_sync_active` is `true` (a frame the daemon has decided to release past its
    /// `DECSET 2026` hold bound, or a terminal's final exit screen), the encoded wire frames carry
    /// `SYNC_ACTIVE = 0` so downstream clients do not hold them a second time.
    ///
    /// `sync_epoch` is the terminal's monotonic count of observed `DECSET 2026` openings; advancing
    /// it bumps `rev` even when no cells changed so an empty synchronized update still surfaces
    /// [`cells_flags::USES_SYNC`] to subscribers whose last-sent epoch is behind.
    pub fn sync<'a, 't>(
        &'a mut self,
        term: &'t Term,
        suppress_sync_active: bool,
        sync_epoch: u64,
    ) -> Result<SyncedCells<'a, 't>, String> {
        let cols = term.cols().map_err(|e| format!("cols: {e}"))?;
        let rows = term.rows().map_err(|e| format!("rows: {e}"))?;
        let alt_screen = matches!(term.active_screen(), Ok(Screen::Alternate));
        let colors = read_color_overrides(term);
        let sync_active = !suppress_sync_active && term.mode(VtMode::SYNC_OUTPUT).unwrap_or(false);
        let reverse_video = term.mode(VtMode::REVERSE_COLORS).unwrap_or(false);

        let st = &mut self.state;
        let need_new_epoch = !st.synced
            || st.cur_dims != (cols, rows)
            || st.cur_alt_screen != alt_screen
            || st.cur_row_ids.len() != usize::from(rows);

        if !need_new_epoch {
            // Sample Ghostty's per-row dirty bits BEFORE RenderState::update clears them.
            // Ghostty 1.0.1 sets RenderState::dirty = Full and marks every render row dirty on
            // viewport_pin scrolls, so pre_dirty distinguishes edited rows from cleanly shifted rows.
            st.pre_dirty.clear();
            st.pre_dirty.reserve(usize::from(rows));
            for y in 0..rows {
                let dirty = term
                    .grid_ref(Point::Viewport(Coordinate { x: 0, y: u32::from(y) }))
                    .and_then(|g| g.row()?.is_dirty())
                    .unwrap_or(true);
                st.pre_dirty.push(dirty);
            }
        }

        let snapshot = self.render_state.update(term).map_err(|e| format!("RenderState::update: {e}"))?;
        let cursor = read_cursor_snap(&snapshot)?;

        if need_new_epoch {
            st.reset_epoch_from_snapshot(
                &snapshot,
                cols,
                rows,
                alt_screen,
                cursor,
                colors,
                sync_active,
                sync_epoch,
                reverse_video,
            )?;
            let _ = snapshot.clean();
            return Ok(SyncedCells { snapshot, state: st, term });
        }

        let dirty_kind = snapshot.dirty().map_err(|e| format!("snapshot.dirty: {e}"))?;
        let meta_changed = cursor != st.cur_cursor
            || colors != st.cur_colors
            || sync_active != st.cur_sync_active
            || sync_epoch != st.cur_sync_epoch
            || reverse_video != st.cur_reverse_video;

        if dirty_kind == Dirty::Clean {
            if meta_changed {
                st.rev += 1;
                st.cur_cursor = cursor;
                st.cur_colors = colors;
                st.cur_sync_active = sync_active;
                st.cur_sync_epoch = sync_epoch;
                st.cur_reverse_video = reverse_video;
            }
            return Ok(SyncedCells { snapshot, state: st, term });
        }

        // Gather current row metadata once.
        st.next_row_ids.clear();
        st.next_wrapped.clear();
        st.next_has_hyperlink.clear();
        st.next_row_dirty.clear();
        {
            let mut rit = st.row_iter.update(&snapshot).map_err(|e| format!("RowIterator::update: {e}"))?;
            let mut y: u16 = 0;
            while let Some(row) = rit.next() {
                if y >= rows {
                    break;
                }
                let id = row.id().map_err(|e| format!("row.id({y}): {e}"))?;
                let raw_row = row.raw_row().map_err(|e| format!("raw_row({y}): {e}"))?;
                let wrapped = raw_row.is_wrapped().unwrap_or(false);
                let has_link = raw_row.has_hyperlink().unwrap_or(false);
                let rdirty = row.dirty().unwrap_or(true);
                st.next_row_ids.push(id);
                st.next_wrapped.push(wrapped);
                st.next_has_hyperlink.push(has_link);
                st.next_row_dirty.push(rdirty);
                y += 1;
            }
        }
        if st.next_row_ids.len() != usize::from(rows) {
            st.reset_epoch_from_snapshot(
                &snapshot,
                cols,
                rows,
                alt_screen,
                cursor,
                colors,
                sync_active,
                sync_epoch,
                reverse_video,
            )?;
            let _ = snapshot.clean();
            return Ok(SyncedCells { snapshot, state: st, term });
        }

        // Map previous RowId -> unique row index so clean scrolled rows preserve their content gen.
        // Ghostty invariant (verified in vendored Screen.zig / PageList.zig): every structural
        // operation that sets `page.dirty = true` without marking every individual
        // `page_row.dirty` (such as `cursorScrollAbove`, `cursorScrollAboveRotate`,
        // `cursorScrollRegionUp`, `eraseRows`, `insertLines`/`deleteLines`) also calls
        // `invalidateNodeLayout(node)`, bumping `node.serial` and therefore changing `RowId`
        // (`(node.serial, pin.y + 1)`). Thus matching `RowId` + `!pre_dirty` (+ `!row.dirty` on
        // `Dirty::Partial`) + `wrapped` + `has_hyperlink` preserves per-row generations accurately
        // across arbitrary scroll chains while catching every in-place edit.
        st.prev_pos.clear();
        for (p, &id) in st.cur_row_ids.iter().enumerate() {
            st.prev_pos.entry(id).and_modify(|slot| *slot = None).or_insert(Some(p));
        }

        let next_gen = st.rev + 1;
        st.next_row_gen.clear();
        st.next_row_gen.reserve(usize::from(rows));
        let mut any_row_mutated = false;
        for y in 0..usize::from(rows) {
            let id = st.next_row_ids[y];
            let row_dirty =
                if dirty_kind == Dirty::Partial { st.next_row_dirty[y] || st.pre_dirty[y] } else { st.pre_dirty[y] };
            let preserved = if !row_dirty
                && let Some(&Some(p)) = st.prev_pos.get(&id)
                && st.next_wrapped[y] == st.cur_wrapped[p]
                && st.next_has_hyperlink[y] == st.cur_has_hyperlink[p]
            {
                Some(st.cur_row_gen[p])
            } else {
                None
            };
            match preserved {
                Some(g) => st.next_row_gen.push(g),
                None => {
                    st.next_row_gen.push(next_gen);
                    any_row_mutated = true;
                }
            }
        }

        let ids_shifted = st.next_row_ids != st.cur_row_ids;
        if any_row_mutated || ids_shifted || meta_changed {
            st.rev = next_gen;
            std::mem::swap(&mut st.cur_row_ids, &mut st.next_row_ids);
            std::mem::swap(&mut st.cur_row_gen, &mut st.next_row_gen);
            std::mem::swap(&mut st.cur_wrapped, &mut st.next_wrapped);
            std::mem::swap(&mut st.cur_has_hyperlink, &mut st.next_has_hyperlink);
            st.cur_cursor = cursor;
            st.cur_colors = colors;
            st.cur_sync_active = sync_active;
            st.cur_sync_epoch = sync_epoch;
            st.cur_reverse_video = reverse_video;
        }
        let _ = snapshot.clean();
        Ok(SyncedCells { snapshot, state: st, term })
    }
}

impl TrackerState {
    #[allow(clippy::too_many_arguments)]
    fn reset_epoch_from_snapshot(
        &mut self,
        snapshot: &libghostty_vt::render::Snapshot<'static, '_>,
        cols: u16,
        rows: u16,
        alt_screen: bool,
        cursor: CursorSnap,
        colors: ColorOverrides,
        sync_active: bool,
        sync_epoch: u64,
        reverse_video: bool,
    ) -> Result<(), String> {
        self.synced = false;
        self.epoch += 1;
        self.rev += 1;
        let rev = self.rev;
        self.cur_row_ids.clear();
        self.cur_row_gen.clear();
        self.cur_wrapped.clear();
        self.cur_has_hyperlink.clear();
        let mut rit = self.row_iter.update(snapshot).map_err(|e| format!("RowIterator::update: {e}"))?;
        let mut y: u16 = 0;
        while let Some(row) = rit.next() {
            if y >= rows {
                break;
            }
            let id = row.id().map_err(|e| format!("row.id({y}): {e}"))?;
            let raw_row = row.raw_row().map_err(|e| format!("raw_row({y}): {e}"))?;
            let wrapped = raw_row.is_wrapped().unwrap_or(false);
            let has_link = raw_row.has_hyperlink().unwrap_or(false);
            self.cur_row_ids.push(id);
            self.cur_row_gen.push(rev);
            self.cur_wrapped.push(wrapped);
            self.cur_has_hyperlink.push(has_link);
            y += 1;
        }
        self.cur_dims = (cols, rows);
        self.cur_alt_screen = alt_screen;
        self.cur_cursor = cursor;
        self.cur_colors = colors;
        self.cur_sync_active = sync_active;
        self.cur_sync_epoch = sync_epoch;
        self.cur_reverse_video = reverse_video;
        self.synced = true;
        Ok(())
    }
}

impl SyncedCells<'_, '_> {
    pub fn epoch(&self) -> u64 {
        self.state.epoch
    }

    pub fn rev(&self) -> u64 {
        self.state.rev
    }

    /// Captures the synced screen state as a [`CellsBaseline`] that can be cloned onto every
    /// subscriber updated in this pass.
    pub fn to_baseline(&self) -> CellsBaseline {
        CellsBaseline {
            epoch: self.state.epoch,
            last_gen: self.state.rev,
            row_ids: self.state.cur_row_ids.clone(),
            cursor: self.state.cur_cursor,
            colors: self.state.cur_colors.clone(),
            sync_active: self.state.cur_sync_active,
            reverse_video: self.state.cur_reverse_video,
        }
    }

    /// Encodes a `FULL` live `CELLS` body (`frame_id = 1`) from this already-synced snapshot.
    pub fn encode_full(&mut self, seq: u64, uses_sync: bool) -> Result<EncodedCells, String> {
        let (cols, rows) = self.state.cur_dims;
        let mut styles: Vec<WireStyle> = Vec::new();
        let mut style_map: HashMap<WireStyle, u16> = HashMap::new();
        let mut style_overflow = false;
        let mut clusters: Vec<String> = Vec::new();
        let mut cluster_map: HashMap<String, u32> = HashMap::new();
        let mut uris: Vec<String> = Vec::new();
        let mut uri_map: HashMap<String, u16> = HashMap::new();
        let mut spans: Vec<WireLinkSpan> = Vec::new();
        let mut wire_rows: Vec<WireRow> = Vec::new();

        {
            let st = &mut *self.state;
            let mut rit = st.row_iter.update(&self.snapshot).map_err(|e| format!("RowIterator::update(full): {e}"))?;
            let mut y: u16 = 0;
            while let Some(row) = rit.next() {
                if y >= rows {
                    break;
                }
                let yu = usize::from(y);
                let wrapped = st.cur_wrapped.get(yu).copied().unwrap_or(false);
                let has_link = st.cur_has_hyperlink.get(yu).copied().unwrap_or(false);
                let row_spans_start = spans.len();
                let styles_before = styles.len();
                let mut cells = encode_render_row(
                    self.term,
                    y,
                    cols,
                    row,
                    &mut st.cell_iter,
                    has_link,
                    &mut st.grapheme_buf,
                    &mut st.uri_buf,
                    &mut styles,
                    &mut style_map,
                    &mut style_overflow,
                    &mut clusters,
                    &mut cluster_map,
                    &mut uris,
                    &mut uri_map,
                    &mut spans,
                )?;
                sanitize_wide_pairing(&mut cells);
                let max_link_end = spans[row_spans_start..].iter().map(|s| usize::from(s.end_col)).max().unwrap_or(0);
                trim_trailing_blanks(&mut cells, &styles, wrapped, max_link_end);
                // On FULL, omit rows that are completely blank, unwrapped, and have no hyperlinks.
                if !cells.is_empty() || wrapped || spans.len() > row_spans_start {
                    wire_rows.push(WireRow {
                        row_y: y,
                        flags: if wrapped { row_flags::SOFT_WRAPPED } else { 0 },
                        cells,
                    });
                } else {
                    rollback_styles(&mut styles, &mut style_map, styles_before);
                }
                y += 1;
            }
        }
        if style_overflow {
            crate::log("cells: style table reached 65535-entry wire cap on live FULL; excess styles clamped");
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
        if !spans.is_empty() {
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
            styles,
            rows: wire_rows,
            clusters,
            hyperlinks: (!spans.is_empty()).then_some(WireHyperlinks { uris, spans }),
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
            // Fast path: no vertical row shifts since `baseline.last_gen`.
            for y in 0..row_count {
                if self.state.cur_row_gen[y] > baseline.last_gen {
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
                            && self.state.cur_row_gen[y] <= baseline.last_gen;
                        if unchanged {
                            clean_shifted += 1;
                        } else {
                            self.state.row_selected[y] = true;
                        }
                    } else {
                        // Newly vacated slot inside [top, bottom): inspect (blank omitted in pass 2).
                        self.state.row_selected[y] = true;
                    }
                } else {
                    let unchanged = self.state.cur_row_ids[y] == baseline.row_ids[y]
                        && self.state.cur_row_gen[y] <= baseline.last_gen;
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
                let unchanged =
                    self.state.cur_row_ids[y] == baseline.row_ids[y] && self.state.cur_row_gen[y] <= baseline.last_gen;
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
                    frame_id: 2, // placeholder for validation; overwritten by cells_head per sub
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

        // Encode selected rows.
        let mut styles: Vec<WireStyle> = Vec::new();
        let mut style_map: HashMap<WireStyle, u16> = HashMap::new();
        let mut style_overflow = false;
        let mut clusters: Vec<String> = Vec::new();
        let mut cluster_map: HashMap<String, u32> = HashMap::new();
        let mut uris: Vec<String> = Vec::new();
        let mut uri_map: HashMap<String, u16> = HashMap::new();
        let mut spans: Vec<WireLinkSpan> = Vec::new();
        let mut wire_rows: Vec<WireRow> = Vec::new();

        {
            let st = &mut *self.state;
            let mut rit = st.row_iter.update(&self.snapshot).map_err(|e| format!("RowIterator::update(delta): {e}"))?;
            let mut y: u16 = 0;
            while let Some(row) = rit.next() {
                if y >= rows {
                    break;
                }
                let yu = usize::from(y);
                if st.row_selected[yu] {
                    let wrapped = st.cur_wrapped[yu];
                    let has_link = st.cur_has_hyperlink[yu];
                    let row_spans_start = spans.len();
                    let styles_before = styles.len();
                    let mut cells = encode_render_row(
                        self.term,
                        y,
                        cols,
                        row,
                        &mut st.cell_iter,
                        has_link,
                        &mut st.grapheme_buf,
                        &mut st.uri_buf,
                        &mut styles,
                        &mut style_map,
                        &mut style_overflow,
                        &mut clusters,
                        &mut cluster_map,
                        &mut uris,
                        &mut uri_map,
                        &mut spans,
                    )?;
                    sanitize_wide_pairing(&mut cells);
                    let max_link_end =
                        spans[row_spans_start..].iter().map(|s| usize::from(s.end_col)).max().unwrap_or(0);
                    trim_trailing_blanks(&mut cells, &styles, wrapped, max_link_end);
                    let row_is_blank = cells.is_empty() && !wrapped && spans.len() == row_spans_start;
                    // On a row freshly vacated to blank by HAS_SCROLL, omit the blank row.
                    let vacated_by_scroll = scroll_shift.is_some_and(|sc| {
                        y >= sc.top && y < sc.bottom && {
                            let src = i32::from(y) - i32::from(sc.delta);
                            src < i32::from(sc.top) || src >= i32::from(sc.bottom)
                        }
                    });
                    if !(vacated_by_scroll && row_is_blank) {
                        wire_rows.push(WireRow {
                            row_y: y,
                            flags: if wrapped { row_flags::SOFT_WRAPPED } else { 0 },
                            cells,
                        });
                    } else {
                        rollback_styles(&mut styles, &mut style_map, styles_before);
                    }
                }
                y += 1;
            }
        }
        if style_overflow {
            crate::log("cells: style table reached 65535-entry wire cap on live delta; excess styles clamped");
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
        if !spans.is_empty() {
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
            styles,
            rows: wire_rows,
            clusters,
            hyperlinks: (!spans.is_empty()).then_some(WireHyperlinks { uris, spans }),
        };
        let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(delta): {e}"))?;
        Ok(Some(EncodedCells { is_full: false, body: body.into() }))
    }
}

/// Encodes a scrollback `Op::View` slice (`FULL | VIEW`, cursor hidden, `frame_id = 1`)
/// covering screen rows `top..top + rows` without disturbing `CellsTracker`'s live `RenderState`.
pub fn encode_view_cells(term: &Term, seq: u64, top: u32) -> Result<EncodedCells, String> {
    let cols = term.cols().map_err(|e| format!("cols: {e}"))?;
    let rows = term.rows().map_err(|e| format!("rows: {e}"))?;
    let total = term.total_rows().map_err(|e| format!("total_rows: {e}"))? as u32;
    let active_start = total.saturating_sub(u32::from(rows));
    let colors = read_color_overrides(term);
    let reverse_video = term.mode(VtMode::REVERSE_COLORS).unwrap_or(false);

    let mut styles: Vec<WireStyle> = Vec::new();
    let mut style_map: HashMap<WireStyle, u16> = HashMap::new();
    let mut style_overflow = false;
    let mut clusters: Vec<String> = Vec::new();
    let mut cluster_map: HashMap<String, u32> = HashMap::new();
    let mut uris: Vec<String> = Vec::new();
    let mut uri_map: HashMap<String, u16> = HashMap::new();
    let mut spans: Vec<WireLinkSpan> = Vec::new();
    let mut wire_rows: Vec<WireRow> = Vec::new();
    let mut chars_buf = vec!['\0'; 16];
    let mut uri_buf = Vec::with_capacity(256);

    for rel_y in 0..rows {
        let screen_y = top.saturating_add(u32::from(rel_y));
        if screen_y >= total {
            break;
        }
        let mut wrapped = false;
        let mut row_has_link = false;
        let mut row_cells: Vec<WireCell> = Vec::with_capacity(usize::from(cols));
        let row_spans_start = spans.len();
        let styles_before = styles.len();
        let mut open_span: Option<(u16, u16, u16)> = None; // (start_col, end_col, uri_idx)

        for x in 0..cols {
            let pt = if screen_y >= active_start {
                Point::Active(Coordinate { x, y: screen_y - active_start })
            } else {
                Point::History(Coordinate { x, y: screen_y })
            };
            let g = term.grid_ref(pt).map_err(|e| format!("view grid_ref({x},{screen_y}): {e}"))?;
            if x == 0 {
                let r = g.row().map_err(|e| format!("view row({screen_y}): {e}"))?;
                wrapped = r.is_wrapped().unwrap_or(false);
                row_has_link = r.has_hyperlink().unwrap_or(false);
            }
            let cell = g.cell().map_err(|e| format!("view cell({x},{screen_y}): {e}"))?;
            let (wide, styled, tag, has_text, cp, cell_has_link) = cell
                .get_multi((Wide, HasStyling, ContentTag, HasText, Codepoint, HasHyperlink))
                .map_err(|e| format!("view cell.get_multi({x},{screen_y}): {e}"))?;

            let wire_cell = if wide == CellWide::SpacerTail {
                let prev_style = row_cells.last().filter(|c| c.width == 2).map_or_else(
                    || intern_style(WireStyle::DEFAULT, &mut styles, &mut style_map, &mut style_overflow),
                    |c| c.style_idx,
                );
                WireCell { content: 0, style_idx: prev_style, width: 0 }
            } else {
                let style = if styled { g.style().unwrap_or_default() } else { Style::default() };
                let ws = convert_style(style, tag, &cell);
                let style_idx = intern_style(ws, &mut styles, &mut style_map, &mut style_overflow);
                let width = match wide {
                    CellWide::Wide => 2,
                    CellWide::Narrow | CellWide::SpacerHead => 1,
                    CellWide::SpacerTail => 0,
                };
                let content = if wide == CellWide::SpacerHead
                    || matches!(tag, CellContentTag::BgColorPalette | CellContentTag::BgColorRgb)
                    || !has_text
                {
                    0
                } else if tag == CellContentTag::CodepointGrapheme {
                    let len = match g.graphemes(&mut chars_buf) {
                        Err(libghostty_vt::Error::OutOfSpace { required }) => {
                            chars_buf.resize(required, '\0');
                            g.graphemes(&mut chars_buf)
                        }
                        r => r,
                    }
                    .unwrap_or(0);
                    intern_grapheme_chars(&chars_buf[..len], &mut clusters, &mut cluster_map)
                } else {
                    sanitize_scalar(cp)
                };
                WireCell { content, style_idx, width }
            };

            if row_has_link {
                let cell_uri_idx = if cell_has_link {
                    read_grid_ref_hyperlink(&g, &mut uri_buf, &mut uris, &mut uri_map)
                } else if wide == CellWide::SpacerTail {
                    open_span.and_then(|(_, end, uid)| (end == x).then_some(uid))
                } else {
                    None
                };
                advance_link_span(rel_y, x, cell_uri_idx, &mut open_span, &mut spans);
            }

            row_cells.push(wire_cell);
        }
        flush_link_span(rel_y, &mut open_span, &mut spans);

        sanitize_wide_pairing(&mut row_cells);
        let max_link_end = spans[row_spans_start..].iter().map(|s| usize::from(s.end_col)).max().unwrap_or(0);
        trim_trailing_blanks(&mut row_cells, &styles, wrapped, max_link_end);
        if !row_cells.is_empty() || wrapped || spans.len() > row_spans_start {
            wire_rows.push(WireRow {
                row_y: rel_y,
                flags: if wrapped { row_flags::SOFT_WRAPPED } else { 0 },
                cells: row_cells,
            });
        } else {
            rollback_styles(&mut styles, &mut style_map, styles_before);
        }
    }
    if style_overflow {
        crate::log("cells: style table reached 65535-entry wire cap on VIEW; excess styles clamped");
    }

    let include_colors = !colors_are_default(&colors);
    let mut flags = cells_flags::FULL | cells_flags::VIEW;
    if reverse_video {
        flags |= cells_flags::REVERSE_VIDEO;
    }
    if include_colors {
        flags |= cells_flags::HAS_COLORS;
    }
    if !spans.is_empty() {
        flags |= cells_flags::HAS_HYPERLINKS;
    }

    let frame = CellsFrame {
        header: CellsHeader {
            seq,
            frame_id: 1,
            cols,
            rows,
            flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: wire_rows.len() as u16,
        },
        scroll: None,
        colors: include_colors.then_some(colors),
        styles,
        rows: wire_rows,
        clusters,
        hyperlinks: (!spans.is_empty()).then_some(WireHyperlinks { uris, spans }),
    };
    let body = encode_cells_body(&frame).map_err(|e| format!("encode_cells_body(VIEW): {e}"))?;
    Ok(EncodedCells { is_full: true, body: body.into() })
}

#[allow(clippy::too_many_arguments)]
fn encode_render_row(
    term: &Term,
    y: u16,
    cols: u16,
    row: &libghostty_vt::render::RowIteration<'static, '_>,
    cell_iter: &mut CellIterator<'static>,
    row_has_link: bool,
    grapheme_buf: &mut String,
    uri_buf: &mut Vec<u8>,
    styles: &mut Vec<WireStyle>,
    style_map: &mut HashMap<WireStyle, u16>,
    style_overflow: &mut bool,
    clusters: &mut Vec<String>,
    cluster_map: &mut HashMap<String, u32>,
    uris: &mut Vec<String>,
    uri_map: &mut HashMap<String, u16>,
    spans: &mut Vec<WireLinkSpan>,
) -> Result<Vec<WireCell>, String> {
    let raw_cells = row.cells_raw().map_err(|e| format!("cells_raw({y}): {e}"))?;
    let mut cell_it = cell_iter.update(row).map_err(|e| format!("CellIterator::update({y}): {e}"))?;
    let mut out = Vec::with_capacity(usize::from(cols));
    let mut open_span: Option<(u16, u16, u16)> = None;

    for (col_idx, cell) in raw_cells.enumerate() {
        if col_idx >= usize::from(cols) {
            break;
        }
        let x = col_idx as u16;
        let (wide, styled, tag, has_text, cp, cell_has_link) = cell
            .get_multi((Wide, HasStyling, ContentTag, HasText, Codepoint, HasHyperlink))
            .map_err(|e| format!("cell.get_multi({x},{y}): {e}"))?;

        let wire_cell = if wide == CellWide::SpacerTail {
            // Ghostty leaves SpacerTail style_id = 0; inherit preceding WideHead's style_idx
            // so cell renderers fill the right half of colored/inverse/underlined wide chars.
            let prev_style = out
                .last()
                .filter(|c: &&WireCell| c.width == 2)
                .map_or_else(|| intern_style(WireStyle::DEFAULT, styles, style_map, style_overflow), |c| c.style_idx);
            WireCell { content: 0, style_idx: prev_style, width: 0 }
        } else {
            let need_select = styled || tag == CellContentTag::CodepointGrapheme;
            if need_select {
                cell_it.select(x).map_err(|e| format!("cell_it.select({x},{y}): {e}"))?;
            }
            let style = if styled { cell_it.style().unwrap_or_default() } else { Style::default() };
            let ws = convert_style(style, tag, &cell);
            let style_idx = intern_style(ws, styles, style_map, style_overflow);
            let width = match wide {
                CellWide::Wide => 2,
                CellWide::Narrow | CellWide::SpacerHead => 1,
                CellWide::SpacerTail => 0,
            };
            let content = if wide == CellWide::SpacerHead
                || matches!(tag, CellContentTag::BgColorPalette | CellContentTag::BgColorRgb)
                || !has_text
            {
                0
            } else if tag == CellContentTag::CodepointGrapheme {
                grapheme_buf.clear();
                match cell_it.graphemes_utf8(grapheme_buf) {
                    Ok(()) => intern_grapheme_str(grapheme_buf, clusters, cluster_map),
                    Err(_) => sanitize_scalar(cp),
                }
            } else {
                sanitize_scalar(cp)
            };
            WireCell { content, style_idx, width }
        };

        if row_has_link {
            let cell_uri_idx = if cell_has_link {
                term.grid_ref(Point::Viewport(Coordinate { x, y: u32::from(y) }))
                    .ok()
                    .and_then(|g| read_grid_ref_hyperlink(&g, uri_buf, uris, uri_map))
            } else if wide == CellWide::SpacerTail {
                open_span.and_then(|(_, end, uid)| (end == x).then_some(uid))
            } else {
                None
            };
            advance_link_span(y, x, cell_uri_idx, &mut open_span, spans);
        }

        out.push(wire_cell);
    }
    flush_link_span(y, &mut open_span, spans);
    Ok(out)
}

fn read_cursor_snap(snapshot: &libghostty_vt::render::Snapshot<'_, '_>) -> Result<CursorSnap, String> {
    let cur = snapshot.cursor().map_err(|e| format!("snapshot.cursor: {e}"))?;
    let shape = match cur.visual_style {
        CursorVisualStyle::Block => WireCursorShape::Block,
        CursorVisualStyle::Bar => WireCursorShape::Bar,
        CursorVisualStyle::Underline => WireCursorShape::Underline,
        CursorVisualStyle::BlockHollow => WireCursorShape::BlockHollow,
        _ => WireCursorShape::Block,
    };
    let (visible, col, row, wide_tail) = match cur.viewport {
        Some(vp) => (cur.visible, vp.x, vp.y, vp.at_wide_tail),
        None => (false, 0, 0, false),
    };
    let flags = CellsHeader::pack_cursor_flags(visible, cur.blinking, wide_tail, shape, cur.password_input);
    Ok(CursorSnap { col, row, flags })
}

fn read_color_overrides(term: &Term) -> ColorOverrides {
    let fg = match (term.fg_color(), term.default_fg_color()) {
        (Ok(Some(c)), Ok(def)) if Some(c) != def => ColorSpec::Rgb(c.r, c.g, c.b),
        _ => ColorSpec::Default,
    };
    let bg = match (term.bg_color(), term.default_bg_color()) {
        (Ok(Some(c)), Ok(def)) if Some(c) != def => ColorSpec::Rgb(c.r, c.g, c.b),
        _ => ColorSpec::Default,
    };
    let cursor = match (term.cursor_color(), term.default_cursor_color()) {
        (Ok(Some(c)), Ok(def)) if Some(c) != def => ColorSpec::Rgb(c.r, c.g, c.b),
        _ => ColorSpec::Default,
    };
    let mut palette = Vec::new();
    if let (Ok(cur), Ok(def)) = (term.color_palette(), term.default_color_palette()) {
        for i in 0..256usize {
            if cur.0[i] != def.0[i] {
                let c = cur.0[i];
                palette.push(PaletteOverride { idx: i as u8, r: c.r, g: c.g, b: c.b });
            }
        }
    }
    ColorOverrides { fg, bg, cursor, palette }
}

fn colors_are_default(c: &ColorOverrides) -> bool {
    c.fg == ColorSpec::Default && c.bg == ColorSpec::Default && c.cursor == ColorSpec::Default && c.palette.is_empty()
}

fn convert_color(c: StyleColor) -> ColorSpec {
    match c {
        StyleColor::None => ColorSpec::Default,
        StyleColor::Palette(i) => ColorSpec::Palette(i.0),
        StyleColor::Rgb(rgb) => ColorSpec::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn convert_style(s: Style, tag: CellContentTag, cell: &libghostty_vt::screen::Cell) -> WireStyle {
    let fg = convert_color(s.fg_color);
    let bg = match tag {
        CellContentTag::BgColorPalette => {
            cell.bg_color_palette().map_or_else(|_| convert_color(s.bg_color), |i| ColorSpec::Palette(i.0))
        }
        CellContentTag::BgColorRgb => {
            cell.bg_color_rgb().map_or_else(|_| convert_color(s.bg_color), |c| ColorSpec::Rgb(c.r, c.g, c.b))
        }
        _ => convert_color(s.bg_color),
    };
    let mut attrs: u16 = 0;
    if s.bold {
        attrs |= cell_attrs::BOLD;
    }
    if s.faint {
        attrs |= cell_attrs::DIM;
    }
    if s.italic {
        attrs |= cell_attrs::ITALIC;
    }
    if s.blink {
        attrs |= cell_attrs::BLINK;
    }
    if s.inverse {
        attrs |= cell_attrs::INVERSE;
    }
    if s.invisible {
        attrs |= cell_attrs::CONCEAL;
    }
    if s.strikethrough {
        attrs |= cell_attrs::STRIKE;
    }
    if s.overline {
        attrs |= cell_attrs::OVERLINE;
    }
    let ul_kind = match s.underline {
        Underline::None => cell_attrs::UNDERLINE_NONE,
        Underline::Single => cell_attrs::UNDERLINE_SINGLE,
        Underline::Double => cell_attrs::UNDERLINE_DOUBLE,
        Underline::Curly => cell_attrs::UNDERLINE_CURLY,
        Underline::Dotted => cell_attrs::UNDERLINE_DOTTED,
        Underline::Dashed => cell_attrs::UNDERLINE_DASHED,
        _ => cell_attrs::UNDERLINE_SINGLE,
    };
    attrs |= ul_kind << cell_attrs::UNDERLINE_SHIFT;
    let ul = if ul_kind != cell_attrs::UNDERLINE_NONE {
        let u = convert_color(s.underline_color);
        if u != ColorSpec::Default {
            attrs |= cell_attrs::UNDERLINE_COLOR;
        }
        u
    } else {
        ColorSpec::Default
    };
    WireStyle { fg, bg, ul, attrs }
}

fn intern_style(
    style: WireStyle,
    styles: &mut Vec<WireStyle>,
    map: &mut HashMap<WireStyle, u16>,
    overflow: &mut bool,
) -> u16 {
    if let Some(&idx) = map.get(&style) {
        return idx;
    }
    if styles.len() >= usize::from(u16::MAX) {
        *overflow = true;
        return map.get(&WireStyle::DEFAULT).copied().unwrap_or(0);
    }
    let idx = styles.len() as u16;
    styles.push(style);
    map.insert(style, idx);
    idx
}

fn rollback_styles(styles: &mut Vec<WireStyle>, map: &mut HashMap<WireStyle, u16>, before: usize) {
    while styles.len() > before {
        if let Some(s) = styles.pop() {
            map.remove(&s);
        }
    }
}

fn sanitize_wide_pairing(cells: &mut [WireCell]) {
    let mut i = 0;
    while i < cells.len() {
        match cells[i].width {
            2 => {
                if i + 1 < cells.len() && cells[i + 1].width == 0 {
                    i += 2;
                } else {
                    cells[i].width = 1;
                    i += 1;
                }
            }
            0 => {
                cells[i].width = 1;
                cells[i].content = 0;
                i += 1;
            }
            _ => i += 1,
        }
    }
}

fn sanitize_scalar(cp: u32) -> u32 {
    if cp == 0 {
        0
    } else if let Some(ch) = char::from_u32(cp)
        && !ch.is_control()
    {
        cp
    } else {
        char::REPLACEMENT_CHARACTER as u32
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn intern_grapheme_str(s: &str, clusters: &mut Vec<String>, map: &mut HashMap<String, u32>) -> u32 {
    let cleaned: std::borrow::Cow<'_, str> = if s.chars().any(char::is_control) {
        std::borrow::Cow::Owned(
            s.chars().map(|c| if c.is_control() { char::REPLACEMENT_CHARACTER } else { c }).collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(s)
    };
    let s = cleaned.as_ref();
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    if chars.next().is_none() {
        return first as u32;
    }
    let capped = truncate_utf8(s, CELLS_MAX_CLUSTER_BYTES);
    if capped.is_empty() {
        return first as u32;
    }
    if let Some(&idx) = map.get(capped) {
        return CELLS_CLUSTER_BASE + idx;
    }
    let Ok(idx) = u32::try_from(clusters.len()) else {
        return first as u32;
    };
    if CELLS_CLUSTER_BASE.checked_add(idx).is_none() {
        return first as u32;
    }
    let owned = capped.to_owned();
    clusters.push(owned.clone());
    map.insert(owned, idx);
    CELLS_CLUSTER_BASE + idx
}

fn intern_grapheme_chars(chars: &[char], clusters: &mut Vec<String>, map: &mut HashMap<String, u32>) -> u32 {
    match chars {
        [] => 0,
        [c] => *c as u32,
        many => {
            let mut s = String::new();
            for &c in many {
                if s.len() + c.len_utf8() > CELLS_MAX_CLUSTER_BYTES {
                    break;
                }
                s.push(c);
            }
            intern_grapheme_str(&s, clusters, map)
        }
    }
}

fn read_grid_ref_hyperlink(
    g: &GridRef<'_>,
    uri_buf: &mut Vec<u8>,
    uris: &mut Vec<String>,
    uri_map: &mut HashMap<String, u16>,
) -> Option<u16> {
    if uri_buf.len() < 256 {
        uri_buf.resize(256, 0);
    }
    let len = match g.hyperlink_uri(uri_buf) {
        Ok(0) => return None,
        Ok(n) => n,
        Err(libghostty_vt::Error::OutOfSpace { required }) => {
            if required > CELLS_MAX_URI_BYTES {
                return None;
            }
            uri_buf.resize(required, 0);
            g.hyperlink_uri(uri_buf).ok()?
        }
        Err(_) => return None,
    };
    if len == 0 || len > CELLS_MAX_URI_BYTES {
        return None;
    }
    let uri = std::str::from_utf8(&uri_buf[..len]).ok()?;
    if let Some(&idx) = uri_map.get(uri) {
        return Some(idx);
    }
    if uris.len() >= usize::from(u16::MAX) {
        return None;
    }
    let idx = uris.len() as u16;
    let owned = uri.to_owned();
    uris.push(owned.clone());
    uri_map.insert(owned, idx);
    Some(idx)
}

fn advance_link_span(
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

/// Drops trailing default-styled empty cells (`content == 0`, `WireStyle::DEFAULT`, `width == 1`)
/// when the row is not soft-wrapped, never trimming past `min_keep` (e.g. an OSC 8 link span).
fn trim_trailing_blanks(cells: &mut Vec<WireCell>, styles: &[WireStyle], wrapped: bool, min_keep: usize) {
    if wrapped {
        return;
    }
    while cells.len() > min_keep {
        let last = cells[cells.len() - 1];
        if last.content == 0 && last.width == 1 && styles.get(usize::from(last.style_idx)) == Some(&WireStyle::DEFAULT)
        {
            cells.pop();
        } else {
            break;
        }
    }
}

/// Detects the largest contiguous vertical shift of `RowId`s between `prev` and `cur`.
/// Returns `Some(ScrollShift { top, bottom, delta })` with `delta != 0` and
/// `|delta| < bottom - top` when at least one row shifts cleanly.
pub(crate) fn detect_scroll_shift(prev: &[RowId], cur: &[RowId]) -> Option<ScrollShift> {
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

    // Map prev RowId -> row index for O(rows) displacement discovery.
    let mut prev_pos: HashMap<RowId, u16> = HashMap::with_capacity(rows);
    for (py, &id) in prev.iter().enumerate() {
        prev_pos.insert(id, py as u16);
    }

    // Count non-zero displacements (cur_y - prev_y) and pick the best candidate(s).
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

fn eval_displacement(prev: &[RowId], cur: &[RowId], delta: i16) -> Option<ShiftCandidate> {
    let rows = prev.len();
    if delta == 0 {
        return None;
    }
    let k = usize::from(delta.unsigned_abs());
    if k >= rows {
        return None;
    }

    // Find the longest contiguous run of destination rows where cur[y] == prev[y - delta].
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
    use g3d_wire::cells::{decode_cells, encode_cells_payload};

    fn sync_full(tracker: &mut CellsTracker, term: &Term, seq: u64, base: &mut CellsBaseline) -> EncodedCells {
        let mut synced = tracker.sync(term, false, 0).unwrap();
        let enc = synced.encode_full(seq, false).unwrap();
        *base = synced.to_baseline();
        enc
    }

    fn sync_delta(tracker: &mut CellsTracker, term: &Term, seq: u64, base: &mut CellsBaseline) -> Option<EncodedCells> {
        let mut synced = tracker.sync(term, false, 0).unwrap();
        let enc = synced.encode_delta(base, seq, false).unwrap();
        *base = synced.to_baseline();
        enc
    }

    #[test]
    fn tracker_emits_full_then_scroll_delta_and_meta_delta() {
        let mut term = Terminal::new(20, 6).unwrap();
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();

        // Initial lines 0..5.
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
        let mut dpayload = Vec::new();
        dpayload.extend_from_slice(&110u64.to_le_bytes());
        dpayload.extend_from_slice(&2u64.to_le_bytes());
        dpayload.extend_from_slice(&delta.body);
        let d = decode_cells(&dpayload).unwrap();
        assert_eq!(d.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
        let dirty_ys: Vec<u16> = d.rows.iter().map(|r| r.row_y).collect();
        assert_eq!(dirty_ys, vec![4, 5], "row 4 edited in-place before scroll + new row 5");
        // Row 4 must contain "line5!".
        let row4: String = d.rows[0].cells.iter().filter_map(|c| char::from_u32(c.content)).collect();
        assert_eq!(row4, "line5!");

        // Pure scroll without modifying previous bottom row: only row 5 dirty!
        term.vt_write(b"\r\nline7");
        let delta2 = sync_delta(&mut tracker, &term, 120, &mut base).expect("delta2");
        let mut d2payload = Vec::new();
        d2payload.extend_from_slice(&120u64.to_le_bytes());
        d2payload.extend_from_slice(&3u64.to_le_bytes());
        d2payload.extend_from_slice(&delta2.body);
        let d2 = decode_cells(&d2payload).unwrap();
        assert_eq!(d2.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
        let dirty_ys2: Vec<u16> = d2.rows.iter().map(|r| r.row_y).collect();
        assert!(dirty_ys2.contains(&5), "new bottom row must be dirty: {dirty_ys2:?}");
        for skipped in 0..4u16 {
            assert!(!dirty_ys2.contains(&skipped), "scrolled row {skipped} must be skipped: {dirty_ys2:?}");
        }

        // DECSET 2026 toggle (no RenderState dirty!) -> 0-row delta with SYNC_ACTIVE.
        term.vt_write(b"\x1b[?2026h");
        let sync_delta_f = sync_delta(&mut tracker, &term, 128, &mut base).expect("sync delta");
        assert!(!sync_delta_f.is_full);
        let mut spayload = Vec::new();
        spayload.extend_from_slice(&128u64.to_le_bytes());
        spayload.extend_from_slice(&4u64.to_le_bytes());
        spayload.extend_from_slice(&sync_delta_f.body);
        let sd = decode_cells(&spayload).unwrap();
        assert!(sd.header.is_sync_active());
        assert!(sd.rows.is_empty());

        // OSC 10 fg color override (no RenderState dirty!) -> 0-row delta with HAS_COLORS.
        term.vt_write(b"\x1b]10;#112233\x07");
        let col_delta = sync_delta(&mut tracker, &term, 140, &mut base).expect("color delta");
        let mut cpayload = Vec::new();
        cpayload.extend_from_slice(&140u64.to_le_bytes());
        cpayload.extend_from_slice(&5u64.to_le_bytes());
        cpayload.extend_from_slice(&col_delta.body);
        let cd = decode_cells(&cpayload).unwrap();
        assert_eq!(cd.colors.as_ref().unwrap().fg, ColorSpec::Rgb(0x11, 0x22, 0x33));
        assert!(cd.rows.is_empty());

        // Hidden cursor (DECTCEM ?25l) preserves its real viewport position on live frames.
        term.vt_write(b"\x1b[?25l");
        let cur_delta = sync_delta(&mut tracker, &term, 146, &mut base).expect("hidden cursor delta");
        let mut hpayload = Vec::new();
        hpayload.extend_from_slice(&146u64.to_le_bytes());
        hpayload.extend_from_slice(&6u64.to_le_bytes());
        hpayload.extend_from_slice(&cur_delta.body);
        let hd = decode_cells(&hpayload).unwrap();
        assert!(!hd.header.cursor_visible());
        assert_eq!((hd.header.cursor_col, hd.header.cursor_row), (5, 5));

        // View scrollback slice at top = 0 (contains "line0").
        let view = encode_view_cells(&term, 140, 0).unwrap();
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
        // Verify canonical re-encode.
        assert_eq!(encode_cells_payload(&vd).unwrap(), vpayload);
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
    fn second_subscriber_mid_stream_preserves_existing_delta_baseline() {
        let mut term = Terminal::new(20, 4).unwrap();
        let mut tracker = CellsTracker::new().unwrap();
        let mut base1 = CellsBaseline::default();
        let mut base2 = CellsBaseline::default();
        term.vt_write(b"row0\r\nrow1\r\nrow2");
        let f1 = sync_full(&mut tracker, &term, 10, &mut base1);
        assert!(f1.is_full);

        // Second subscriber joins while tracker is already synced (and even when new output
        // arrived while base1 has not yet flushed): must get FULL without disturbing base1.
        term.vt_write(b"\x1b[2;1HEDIT");
        let f2 = sync_full(&mut tracker, &term, 20, &mut base2);
        assert!(f2.is_full);
        let d2 = decode_body(20, 1, &f2.body);
        assert_eq!(row_ascii(&d2, 0).as_deref(), Some("row0"));
        assert_eq!(row_ascii(&d2, 1).as_deref(), Some("EDIT"));
        assert_eq!(row_ascii(&d2, 2).as_deref(), Some("row2"));

        // base1 was still at gen 1: its delta must still carry row 1 (NOT dropped by base2's FULL!).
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
        // Fast viewer A flushes every step (cleaning Ghostty dirty bits each time); slow viewer B
        // stays at the initial baseline across an in-place row edit, an edit-before-scroll, a
        // second scroll, and a color/reverse-video change. When B catches up in one delta, it
        // must match A bit-for-bit without missing rows whose Ghostty dirty bits A already cleared.
        let mut term = Terminal::new(24, 6).unwrap();
        let mut tracker = CellsTracker::new().unwrap();
        let mut scr_a = vec![String::new(); 6];
        let mut scr_b = vec![String::new(); 6];

        term.vt_write(b"R0\r\nR1\r\nR2\r\nR3\r\nR4\r\nR5");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term, false, 0).unwrap();
            let f = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            let decoded = decode_body(1, 1, &f.body);
            apply_frame_text(&decoded, &mut scr_a);
            apply_frame_text(&decoded, &mut scr_b);
            (ba, bb)
        };

        // Step 1: edit row 2 in place; A flushes (clearing Ghostty dirty bits), B does not.
        term.vt_write(b"\x1b[3;1HR2_MOD");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A step 1");
        assert!(!fa1.is_full);
        apply_frame_text(&decode_body(2, 2, &fa1.body), &mut scr_a);
        assert_eq!(scr_a[2], "R2_MOD");
        assert!(tracker.has_pending_for(&base_b));

        // Step 2: edit bottom row 5 in place AND scroll up 1; A flushes, B does not.
        term.vt_write(b"\x1b[6;3H_TAIL\r\nR6");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A step 2");
        apply_frame_text(&decode_body(3, 3, &fa2.body), &mut scr_a);

        // Step 3: scroll up 1 more + set OSC 10 fg + DECSCNM reverse video; A flushes, B does not.
        term.vt_write(b"\r\nR7\x1b]10;#445566\x07\x1b[?5h");
        let fa3 = sync_delta(&mut tracker, &term, 4, &mut base_a).expect("A step 3");
        apply_frame_text(&decode_body(4, 4, &fa3.body), &mut scr_a);
        assert_eq!(scr_a, vec!["R2_MOD", "R3", "R4", "R5_TAIL", "R6", "R7"]);

        // Now B finally gets window room via FRAME_ACK with NO new PTY output! B's single delta must carry:
        // - scroll -2,
        // - row 0 ("R2_MOD", modified at step 1 then scrolled twice!),
        // - row 3 ("R5_TAIL", modified at step 2 before scrolling!),
        // - rows 4 ("R6") and 5 ("R7"),
        // - skipping clean shifted rows 1 ("R3") and 2 ("R4")!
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
        let mut term = Terminal::new(20, 4).unwrap();
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"hello");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term, false, 0).unwrap();
            let _ = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            (ba, bb)
        };

        // A sees reverse video ON then OFF; B stays paused through both.
        term.vt_write(b"\x1b[?5h");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A reverse on");
        assert!(decode_body(2, 2, &fa1.body).header.is_reverse_video());
        term.vt_write(b"\x1b[?5l");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A reverse off");
        assert!(!decode_body(3, 3, &fa2.body).header.is_reverse_video());

        // B has net zero difference vs its baseline -> must return None (consume no window slot).
        assert!(sync_delta(&mut tracker, &term, 3, &mut base_b).is_none());
    }

    #[test]
    fn dirty_full_partial_selection_emits_only_changed_row_plus_colors() {
        // OSC 4 palette override sets RenderState::Dirty::Full without scrolling.
        // Combined with one row edit in the same burst, the tracker should take the
        // partial-selection path (not a FULL frame) and emit only the edited row.
        let mut term = Terminal::new(20, 5).unwrap();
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
        // DECSTBM rows 1..=4 (0..4) with a fixed status bar on row 4 (index 4).
        // Tests Ghostty's cursorScrollAbove / invalidateNodeLayout path where page.dirty is set.
        let mut term = Terminal::new(20, 5).unwrap();
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(b"\x1b[5;1HSTATUS\x1b[1;4r\x1b[1;1HA\r\nB\r\nC\r\nD");
        let full = sync_full(&mut tracker, &term, 1, &mut base);
        let mut screen = vec![String::new(); 5];
        apply_frame_text(&decode_body(1, 1, &full.body), &mut screen);
        assert_eq!(screen, vec!["A", "B", "C", "D", "STATUS"]);

        // Scroll inside top-anchored region 1..=4 several times: status bar on row 4 stays intact.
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
        let mut term = Terminal::new(20, 4).unwrap();
        let mut tracker = CellsTracker::new().unwrap();
        let mut base = CellsBaseline::default();
        term.vt_write(b"a\r\nb\r\nc\r\nd");
        let _ = sync_full(&mut tracker, &term, 1, &mut base);

        // Scroll up leaving a blank vacated bottom row: blank vacated row must not leave
        // an unused WireStyle::DEFAULT in the style table.
        term.vt_write(b"\r\n");
        let delta = sync_delta(&mut tracker, &term, 2, &mut base).expect("scroll delta");
        let dd = decode_body(2, 2, &delta.body);
        if dd.rows.is_empty() {
            assert!(dd.styles.is_empty(), "0-row scroll delta should not carry unused styles");
        }

        // After invalidate() (e.g. encode failure), next update MUST emit FULL (epoch bumped).
        tracker.invalidate();
        term.vt_write(b"X");
        let recovered = sync_delta(&mut tracker, &term, 3, &mut base).expect("recovered FULL");
        assert!(recovered.is_full, "invalidate() must force next flush to emit FULL");
        let rd = decode_body(3, 1, &recovered.body);
        assert_eq!(row_ascii(&rd, 3).as_deref(), Some("X"));
    }

    #[test]
    fn alt_screen_round_trip_while_slow_viewer_is_paused_bumps_epoch_and_recovers_full() {
        let mut term = Terminal::new(20, 4).unwrap();
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"PRIMARY");
        let (mut base_a, mut base_b) = {
            let mut synced = tracker.sync(&term, false, 0).unwrap();
            let _ = synced.encode_full(1, false).unwrap();
            let ba = synced.to_baseline();
            let bb = ba.clone();
            (ba, bb)
        };
        let ep1 = base_b.epoch();

        // Enter alt screen: fast viewer A syncs (epoch bumps to ep1 + 1).
        term.vt_write(b"\x1b[?1049hALT_VIEW");
        let fa1 = sync_delta(&mut tracker, &term, 2, &mut base_a).expect("A alt FULL");
        assert!(fa1.is_full);
        assert_eq!(row_ascii(&decode_body(2, 1, &fa1.body), 0).as_deref(), Some("ALT_VIEW"));

        // Leave alt screen back to primary: fast viewer A syncs (epoch bumps to ep1 + 2).
        term.vt_write(b"\x1b[?1049l_BACK");
        let fa2 = sync_delta(&mut tracker, &term, 3, &mut base_a).expect("A primary FULL");
        assert!(fa2.is_full);
        assert_eq!(base_a.epoch(), ep1 + 2);

        // Slow viewer B still has epoch == ep1 -> MUST get FULL with PRIMARY_BACK.
        let fb = sync_delta(&mut tracker, &term, 3, &mut base_b).expect("B recovered FULL");
        assert!(fb.is_full, "epoch mismatch must force FULL for slow viewer B");
        assert_eq!(row_ascii(&decode_body(3, 1, &fb.body), 0).as_deref(), Some("PRIMARY_BACK"));
        assert_eq!(base_b.epoch(), base_a.epoch());
    }

    #[test]
    fn uses_sync_is_per_episode_across_meta_delta_row_delta_full_and_view() {
        let mut term = Terminal::new(20, 4).unwrap();
        let mut tracker = CellsTracker::new().unwrap();

        term.vt_write(b"LINE0\r\nLINE1\r\nLINE2\r\nLINE3\r\nLINE4");
        let (f0, mut base) = {
            let mut synced = tracker.sync(&term, false, 0).unwrap();
            let enc = synced.encode_full(1, false).unwrap();
            (decode_body(1, 1, &enc.body), synced.to_baseline())
        };
        assert!(!f0.header.uses_sync());

        // 0-row metadata-only sync episode bump (0 -> 1) emits a delta carrying USES_SYNC = 1.
        let f1 = {
            let mut synced = tracker.sync(&term, false, 1).unwrap();
            let enc = synced.encode_delta(&base, 2, true).unwrap().expect("uses_sync meta delta");
            base = synced.to_baseline();
            decode_body(2, 2, &enc.body)
        };
        assert!(!f1.header.is_full() && f1.rows.is_empty());
        assert!(f1.header.uses_sync());

        // Subsequent row delta and FULL at the SAME sync_epoch (1 == 1) carry USES_SYNC = 0.
        term.vt_write(b"X");
        let f2 = {
            let mut synced = tracker.sync(&term, false, 1).unwrap();
            let enc = synced.encode_delta(&base, 3, false).unwrap().expect("row delta");
            decode_body(3, 3, &enc.body)
        };
        assert!(!f2.header.is_full() && !f2.rows.is_empty() && !f2.header.uses_sync());

        let f3 = {
            let mut synced = tracker.sync(&term, false, 1).unwrap();
            decode_body(4, 1, &synced.encode_full(4, false).unwrap().body)
        };
        assert!(f3.header.is_full() && !f3.header.uses_sync());

        // Next sync episode (1 -> 2) sets USES_SYNC = 1 again on FULL or delta; VIEW never sets it.
        let f4 = {
            let mut synced = tracker.sync(&term, false, 2).unwrap();
            decode_body(5, 1, &synced.encode_full(5, true).unwrap().body)
        };
        assert!(f4.header.is_full() && f4.header.uses_sync());

        let v = encode_view_cells(&term, 6, 0).unwrap();
        let vd = decode_body(6, 1, &v.body);
        assert!(vd.header.is_full() && vd.header.is_view() && !vd.header.uses_sync());
    }
}
