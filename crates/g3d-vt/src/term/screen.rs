//! A terminal screen: active grid + scrollback + cursor + margins.
//!
//! Semantics ported from ghostty `src/terminal/Screen.zig` / `PageList.zig`
//! on a plain rows-in-a-VecDeque store: the active area is the last
//! `rows` entries conceptually; here it is a separate `Vec<Row>` with
//! scrollback rows moving into a `VecDeque` as lines scroll off the top.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::term::charsets::CharsetState;
use crate::term::page::{Cell, Row, SemanticPrompt};
use crate::term::style::Style;

/// DECSCUSR cursor styles (ghostty ansi.zig CursorStyle + cursor.zig).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorStyle {
    #[default]
    Default,
    BlinkingBlock,
    SteadyBlock,
    BlinkingUnderline,
    SteadyUnderline,
    BlinkingBar,
    SteadyBar,
}

#[derive(Clone, Debug, Default)]
pub struct Cursor {
    pub x: usize,
    pub y: usize,
    /// The current pen.
    pub style: Style,
    /// Set when a char was written in the last column; the next print
    /// wraps first (deferred/pending wrap, the classic VT quirk).
    pub pending_wrap: bool,
}

/// Everything DECSC saves (ghostty saved cursor: position, pen, charsets,
/// origin mode, pending wrap).
#[derive(Clone, Debug, Default)]
pub struct SavedCursor {
    pub x: usize,
    pub y: usize,
    pub style: Style,
    pub pending_wrap: bool,
    pub origin: bool,
    pub charsets: CharsetState,
}

/// Receives every row as it leaves the active grid for scrollback (after
/// trimming), in order, on the thread that feeds the terminal. An owner
/// that keeps its own copy of the history (a log, an index, a zoomed-out
/// view) appends from here instead of polling `scrollback`.
///
/// Only a history screen (`max_scrollback > 0`) calls it, and only for rows
/// that enter scrollback by scrolling or by a shrinking height. A height
/// that grows pulls rows back out of scrollback; they are sent again when
/// they leave again. A width change re-wraps the history in place
/// (`resize_reflow`) and sends nothing; neither does `clear_all`.
pub type ScrollbackSink = Arc<dyn Fn(&Row) + Send + Sync>;

/// Virtual `(row_index, col)` tracked across a two-step shrink-then-reflow resize.
type ResizePin = Option<(usize, usize)>;

/// Scroll activity accumulated on a [`Screen`] since the last snapshot sync.
#[derive(Clone, Debug, Default)]
pub struct PendingScroll {
    /// Rows scrolled off row `0` (`scroll_top == 0 && full_width_margins()`,
    /// excluding `CSI M` line deletions).
    pub scrolled_top: u32,
    /// True if at least one full-screen upward scroll (`0..rows`, full width,
    /// not `CSI M`) occurred since the last fill.
    pub saw_full_screen_up: bool,
    /// True if any margin-bounded scroll (`DECSTBM` / `DECSLRM`), downward
    /// scroll (`RI` / `CSI T` / `CSI L`), or `CSI M` line deletion occurred.
    pub saw_margin_scroll: bool,
    /// Per-row half-open column span `(lo, hi)` (`lo < hi`) of cells moved by
    /// margin/downward/delete-line scrolls since the last fill.
    pub margin_moved_cols: Vec<(u16, u16)>,
}

impl PendingScroll {
    pub fn reset(&mut self) {
        self.scrolled_top = 0;
        self.saw_full_screen_up = false;
        self.saw_margin_scroll = false;
        self.margin_moved_cols.fill((0, 0));
    }

    pub fn record_margin_move(
        &mut self,
        rows: usize,
        cols: usize,
        top: usize,
        bottom: usize,
        left: usize,
        right: usize,
    ) {
        if self.margin_moved_cols.len() != rows {
            self.margin_moved_cols.resize(rows, (0, 0));
        }
        let full_hi = cols.min(u16::MAX as usize) as u16;
        if self.saw_full_screen_up {
            // Earlier in the same batch the whole screen scrolled up and now a
            // sub-region or downward scroll moved rows non-uniformly: mark all
            // rows moved in place.
            self.margin_moved_cols.fill((0, full_hi));
            self.saw_full_screen_up = false;
        }
        self.saw_margin_scroll = true;
        let lo = left.min(cols).min(u16::MAX as usize) as u16;
        let hi = (right.saturating_add(1)).min(cols).min(u16::MAX as usize) as u16;
        if lo < hi && rows > 0 {
            let end = bottom.min(rows - 1);
            for slot in &mut self.margin_moved_cols[top.min(end)..=end] {
                if slot.0 >= slot.1 {
                    *slot = (lo, hi);
                } else {
                    slot.0 = slot.0.min(lo);
                    slot.1 = slot.1.max(hi);
                }
            }
        }
    }
}

pub struct Screen {
    pub cols: usize,
    pub rows: usize,

    /// The active grid, exactly `rows` entries.
    pub active: Vec<Row>,
    /// Scrollback, oldest first. Empty for the alternate screen.
    pub scrollback: VecDeque<Row>,
    pub max_scrollback: usize,
    /// Rows ever evicted off the front of scrollback; makes
    /// `evicted + index` a stable absolute row id for selection.
    pub evicted: u64,

    pub cursor: Cursor,
    pub saved_cursor: Option<SavedCursor>,
    pub charsets: CharsetState,

    /// Scroll region, 0-based inclusive.
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    /// Left/right margins (DECSLRM), 0-based inclusive.
    pub left_margin: usize,
    pub right_margin: usize,

    /// Grapheme-cluster state for the print path (mode 2027): x/y of the
    /// previously printed cell, to append combining input.
    pub previous_char: Option<(usize, usize)>,

    /// Scroll tracking accumulated between viewer snapshot syncs.
    pub pending_scroll: PendingScroll,

    /// See [`ScrollbackSink`]; none by default.
    pub scrollback_sink: Option<ScrollbackSink>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            active: (0..rows).map(|_| Row::new()).collect(),
            scrollback: VecDeque::new(),
            max_scrollback,
            evicted: 0,
            cursor: Cursor::default(),
            saved_cursor: None,
            charsets: CharsetState::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            left_margin: 0,
            right_margin: cols - 1,
            previous_char: None,
            pending_scroll: PendingScroll::default(),
            scrollback_sink: None,
        }
    }

    // ------------------------------------------------------------------
    // Row access
    // ------------------------------------------------------------------

    #[inline]
    pub fn row(&self, y: usize) -> &Row {
        &self.active[y]
    }

    #[inline]
    pub fn row_mut(&mut self, y: usize) -> &mut Row {
        &mut self.active[y]
    }

    // ------------------------------------------------------------------
    // Margins
    // ------------------------------------------------------------------

    /// True when the horizontal margins cover the full width.
    #[inline]
    pub fn full_width_margins(&self) -> bool {
        self.left_margin == 0 && self.right_margin == self.cols - 1
    }

    pub fn reset_margins(&mut self) {
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.left_margin = 0;
        self.right_margin = self.cols - 1;
    }

    // ------------------------------------------------------------------
    // Scrolling
    // ------------------------------------------------------------------

    /// Scroll up inside `scroll_top..=scroll_bottom` from `IND`/`LF`/`printWrap`
    /// (`Terminal.index` -> `cursorScrollAbove` / `cursorScrollRegionUp`, preserving `row.wrapped`).
    pub fn scroll_up_index(&mut self, count: usize, style: &Style) {
        self.scroll_up_inner(count, style, false, false);
    }

    /// Scroll the scroll region up by `count` (`CSI S` `SU`): rows leave at the top. When
    /// the region is the full screen width and starts at row 0 and this is
    /// a scrollback screen, evicted rows go to history. Blank rows appear
    /// at the bottom carrying the pen's bg (`style`).
    pub fn scroll_up(&mut self, count: usize, style: &Style) {
        self.scroll_up_inner(count, style, false, true);
    }

    /// Scroll up for `CSI M` (`DL`, delete lines): shifts `scroll_top..=scroll_bottom`
    /// upward without counting as output scrolled off the top of the screen.
    pub fn scroll_up_delete_lines(&mut self, count: usize, style: &Style) {
        self.scroll_up_inner(count, style, true, true);
    }

    fn scroll_up_inner(&mut self, count: usize, style: &Style, is_delete_lines: bool, clear_subregion_wrap: bool) {
        let count = count.min(self.scroll_bottom.saturating_sub(self.scroll_top) + 1);
        if count == 0 {
            return;
        }

        if is_delete_lines {
            self.pending_scroll.record_margin_move(
                self.rows,
                self.cols,
                self.scroll_top,
                self.scroll_bottom,
                self.left_margin,
                self.right_margin,
            );
        } else if self.scroll_top == 0 && self.scroll_bottom + 1 == self.rows && self.full_width_margins() {
            self.pending_scroll.scrolled_top = self.pending_scroll.scrolled_top.saturating_add(count as u32);
            if self.pending_scroll.saw_margin_scroll {
                self.pending_scroll.record_margin_move(
                    self.rows,
                    self.cols,
                    0,
                    self.rows.saturating_sub(1),
                    0,
                    self.cols.saturating_sub(1),
                );
            } else {
                self.pending_scroll.saw_full_screen_up = true;
            }
        } else {
            if self.scroll_top == 0 && self.full_width_margins() {
                self.pending_scroll.scrolled_top = self.pending_scroll.scrolled_top.saturating_add(count as u32);
            }
            self.pending_scroll.record_margin_move(
                self.rows,
                self.cols,
                self.scroll_top,
                self.scroll_bottom,
                self.left_margin,
                self.right_margin,
            );
        }

        if self.full_width_margins() {
            let to_history = self.scroll_top == 0 && self.max_scrollback > 0;
            if to_history {
                for _ in 0..count {
                    let mut row = std::mem::take(&mut self.active[self.scroll_top]);
                    for y in self.scroll_top..self.scroll_bottom {
                        self.active.swap(y, y + 1);
                    }
                    row.trim();
                    if let Some(sink) = &self.scrollback_sink {
                        sink(&row);
                    }
                    self.scrollback.push_back(row);
                    self.active[self.scroll_bottom].clear(style, self.cols);
                }
                for y in self.scroll_top..=self.scroll_bottom {
                    self.active[y].dirty = true;
                }
                if self.scrollback.len() > self.max_scrollback {
                    let overflow = self.scrollback.len() - self.max_scrollback;
                    for _ in 0..overflow {
                        self.scrollback.pop_front();
                    }
                    self.evicted += overflow as u64;
                }
            } else {
                // Ghostty `Terminal.scrollUp` uses `deleteLines` (clearing `wrapped` and trailing
                // `WideSpacerHead` on shifted rows) whenever `delete_lines`, `scroll_top > 0`, or
                // a no-scrollback screen scrolls a proper sub-region (`scroll_bottom + 1 < rows`).
                let clear_wrap = is_delete_lines
                    || (clear_subregion_wrap && (self.scroll_top > 0 || self.scroll_bottom + 1 < self.rows));
                let cols = self.cols;
                if clear_wrap {
                    for y in self.scroll_top..=self.scroll_bottom {
                        let row = &mut self.active[y];
                        row.wrapped = false;
                        row.wrap_continuation = false;
                        if cols > 0
                            && row
                                .cell(cols - 1)
                                .is_some_and(|c| c.content == crate::term::page::CellContent::WideSpacerHead)
                        {
                            row.cell_mut(cols - 1).content = crate::term::page::CellContent::Empty;
                        }
                    }
                }
                // Recycle the evicted rows' Vec<Cell> capacity in place and shift via a
                // single slice rotation (`memmove`). Full-screen scrolls already disable
                // per-row dirty skipping via `pending_scroll`, avoiding walking every row
                // on each `\n`.
                for row in &mut self.active[self.scroll_top..self.scroll_top + count] {
                    row.clear(style, self.cols);
                }
                self.active[self.scroll_top..=self.scroll_bottom].rotate_left(count);
                if self.scroll_top > 0 || self.scroll_bottom + 1 < self.rows {
                    for y in self.scroll_top..=self.scroll_bottom {
                        self.active[y].dirty = true;
                    }
                }
            }
        } else {
            // Margin-limited scroll: clear straddling wide chars at left/right boundaries
            // preserving each cell's style & hyperlink (Ghostty `Terminal.rowWillBeShifted`),
            // then move cell spans within `l..=r` without touching history.
            let (l, r) = (self.left_margin, self.right_margin);
            for y in self.scroll_top..=self.scroll_bottom {
                Self::clear_margin_wide(&mut self.active[y], l, r, self.cols);
            }
            for y in self.scroll_top..=self.scroll_bottom {
                let src_y = y + count;
                if src_y <= self.scroll_bottom {
                    let src: Vec<Cell> =
                        (l..=r).map(|x| self.active[src_y].cell(x).cloned().unwrap_or_default()).collect();
                    let dst = &mut self.active[y];
                    for (i, cell) in src.into_iter().enumerate() {
                        *dst.cell_mut(l + i) = cell;
                    }
                    dst.dirty = true;
                } else {
                    let blank = Cell::blank_with_bg(style);
                    let dst = &mut self.active[y];
                    for x in l..=r {
                        *dst.cell_mut(x) = blank.clone();
                    }
                    dst.dirty = true;
                }
            }
        }
    }

    /// Clear wide characters straddling `left..=right` and orphaned `WideSpacerHead` at
    /// `cols - 1` before a margin-limited row shift, preserving existing cell style & hyperlink
    /// (matches Ghostty `Terminal.rowWillBeShifted`).
    fn clear_margin_wide(row: &mut Row, left: usize, right: usize, cols: usize) {
        if (right + 1 == cols || left < 2)
            && cols > 0
            && row.cell(cols - 1).is_some_and(|c| c.content == crate::term::page::CellContent::WideSpacerHead)
        {
            row.cell_mut(cols - 1).content = crate::term::page::CellContent::Empty;
        }
        if left > 0 && row.cell(left).is_some_and(|c| c.content == crate::term::page::CellContent::WideTail) {
            row.cell_mut(left - 1).content = crate::term::page::CellContent::Empty;
            row.cell_mut(left).content = crate::term::page::CellContent::Empty;
        }
        if right + 1 < cols && row.cell(right).is_some_and(|c| c.content.is_wide_head()) {
            row.cell_mut(right).content = crate::term::page::CellContent::Empty;
            row.cell_mut(right + 1).content = crate::term::page::CellContent::Empty;
        }
    }

    /// Scroll the scroll region down by `count`: blank rows appear at the
    /// top. Never touches scrollback.
    pub fn scroll_down(&mut self, count: usize, style: &Style) {
        let count = count.min(self.scroll_bottom.saturating_sub(self.scroll_top) + 1);
        if count == 0 {
            return;
        }
        self.pending_scroll.record_margin_move(
            self.rows,
            self.cols,
            self.scroll_top,
            self.scroll_bottom,
            self.left_margin,
            self.right_margin,
        );

        if self.full_width_margins() {
            // Ghostty `Terminal.insertLines` / `scrollDown` clears `wrapped` and any trailing
            // `WideSpacerHead` on shifted rows when full-width.
            let cols = self.cols;
            for y in self.scroll_top..=self.scroll_bottom {
                let row = &mut self.active[y];
                row.wrapped = false;
                row.wrap_continuation = false;
                if cols > 0
                    && row.cell(cols - 1).is_some_and(|c| c.content == crate::term::page::CellContent::WideSpacerHead)
                {
                    row.cell_mut(cols - 1).content = crate::term::page::CellContent::Empty;
                }
            }
            for _ in 0..count {
                let mut recycled = self.active.remove(self.scroll_bottom);
                recycled.clear(style, self.cols);
                self.active.insert(self.scroll_top, recycled);
            }
            for y in self.scroll_top..=self.scroll_bottom {
                self.active[y].dirty = true;
            }
        } else {
            let (l, r) = (self.left_margin, self.right_margin);
            for y in self.scroll_top..=self.scroll_bottom {
                Self::clear_margin_wide(&mut self.active[y], l, r, self.cols);
            }
            for y in (self.scroll_top..=self.scroll_bottom).rev() {
                if y >= self.scroll_top + count {
                    let src_y = y - count;
                    let src: Vec<Cell> =
                        (l..=r).map(|x| self.active[src_y].cell(x).cloned().unwrap_or_default()).collect();
                    let dst = &mut self.active[y];
                    for (i, cell) in src.into_iter().enumerate() {
                        *dst.cell_mut(l + i) = cell;
                    }
                    dst.dirty = true;
                } else {
                    let blank = Cell::blank_with_bg(style);
                    let dst = &mut self.active[y];
                    for x in l..=r {
                        *dst.cell_mut(x) = blank.clone();
                    }
                    dst.dirty = true;
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Resize
    // ------------------------------------------------------------------

    /// Resize without reflow matching Ghostty `PageList.resizeWithoutReflow` +
    /// `Screen.cursorReload`: truncates/expands columns in place, then resizes
    /// rows using the same scrollback/bottom-anchored rules as [`Self::resize_reflow`].
    /// Used for the alternate screen (`max_scrollback == 0`) and for the primary
    /// screen when `DECAWM` (`?7`) is off.
    pub fn resize_clamped(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let pull_on_grow = self.cursor.y >= self.rows - 1;

        if cols < self.cols {
            for row in self.scrollback.iter_mut().chain(self.active.iter_mut()) {
                if row.cells.len() > cols {
                    row.cells.truncate(cols);
                }
                // Never leave half a wide char at the right edge (incl. cols == 1).
                if row.cells.len() == cols
                    && let Some(last) = row.cells.last_mut()
                    && last.content.is_wide_head()
                {
                    *last = Cell::default();
                }
                row.trim();
                row.dirty = true;
            }
            self.cursor.x = self.cursor.x.min(cols - 1);
            if let Some(saved) = &mut self.saved_cursor {
                saved.x = saved.x.min(cols - 1);
            }
        } else if cols > self.cols {
            let old_cols = self.cols;
            for row in self.scrollback.iter_mut().chain(self.active.iter_mut()) {
                // Ghostty `PageList.resizeWithoutReflowGrowCols` clones shorter rows into a
                // wider page via `clonePartialRowFrom`, clearing `wrapped` and any trailing
                // `WideSpacerHead` from the old right edge.
                row.wrapped = false;
                if old_cols > 0
                    && row
                        .cell(old_cols - 1)
                        .is_some_and(|c| c.content == crate::term::page::CellContent::WideSpacerHead)
                {
                    row.cell_mut(old_cols - 1).content = crate::term::page::CellContent::Empty;
                }
            }
        }
        self.cols = cols;

        let _ = self.resize_rows_inner(rows, pull_on_grow, false);

        // Ghostty `Screen.resize`: if resize moved a pending-wrap cursor away
        // from the right edge, clear pending_wrap and advance by one column.
        if self.cursor.pending_wrap && self.cursor.x < cols - 1 {
            self.cursor.pending_wrap = false;
            self.cursor.x += 1;
        }
        if let Some(saved) = &mut self.saved_cursor
            && saved.pending_wrap
            && saved.x < cols - 1
        {
            saved.pending_wrap = false;
            saved.x += 1;
        }
        for row in &mut self.active {
            row.dirty = true;
        }
        self.reset_margins();
        self.previous_char = None;
    }

    /// Resize with reflow matching Ghostty `PageList.resize`:
    /// - Same columns: row resize only.
    /// - Growing columns: reflow columns first (unwrapping), then resize rows.
    /// - Shrinking columns: resize rows first (keeping cursor/saved pins intact),
    ///   then reflow columns (rewrapping) and reload pins.
    pub fn resize_reflow(&mut self, cols: usize, rows: usize) {
        use std::cmp::Ordering;
        let cols = cols.max(1);
        let rows = rows.max(1);
        // Ghostty `PageList.resize` computes `pull` from the pre-resize `opts.cursor.y`.
        let pull_on_grow = self.cursor.y >= self.rows - 1;
        match cols.cmp(&self.cols) {
            Ordering::Equal => {
                let _ = self.resize_rows_inner(rows, pull_on_grow, false);
            }
            Ordering::Greater => {
                let cur_pin = Some((self.scrollback.len() + self.cursor.y, self.cursor.x));
                let saved_pin = self.saved_cursor.as_ref().map(|s| (self.scrollback.len() + s.y, s.x));
                self.reflow_cols_only(cols, cur_pin, saved_pin, true);
                let _ = self.resize_rows_inner(rows, pull_on_grow, false);
            }
            Ordering::Less => {
                let (cur_pin, saved_pin) = self.resize_rows_inner(rows, pull_on_grow, true);
                self.reflow_cols_only(cols, cur_pin, saved_pin, true);
            }
        }
    }

    /// Reflow scrollback + active rows to `new_cols` while preserving `self.rows`, matching
    /// Ghostty `PageList.resizeCols` + `ReflowCursor` + `Screen.cursorReload`.
    fn reflow_cols_only(
        &mut self,
        new_cols: usize,
        cursor_pin: Option<(usize, usize)>,
        saved_pin: Option<(usize, usize)>,
        reload_pins: bool,
    ) {
        use crate::term::page::CellContent;

        let old_sb_len = self.scrollback.len();
        let cursor_in_active = cursor_pin.and_then(|(vy, _)| vy.checked_sub(old_sb_len));
        let (remaining_rows, wrapped_before) = if let Some(cy) = cursor_in_active {
            let cy = cy.min(self.active.len().saturating_sub(1));
            let rem = self.rows.saturating_sub(cy + 1);
            let mut wrapped = 0usize;
            for y in 0..=cy {
                if self.active[y].wrap_continuation {
                    wrapped += 1;
                }
            }
            (rem, wrapped)
        } else {
            (0, 0)
        };

        let old_cols = self.cols;
        let scrollback = std::mem::take(&mut self.scrollback);
        let active = std::mem::take(&mut self.active);

        let mut out: Vec<Row> = vec![Row::new()];
        let mut dx = 0usize;
        let mut pending_wrap = false;
        let mut deferred_new_rows = 0usize;
        let mut mapped_cursor: Option<(usize, usize)> = None;
        let mut mapped_saved: Option<(usize, usize)> = None;

        for (virt_idx, mut row) in scrollback.into_iter().chain(active).enumerate() {
            let src_wrap_continuation = row.wrap_continuation;
            let src_wrapped = row.wrapped;

            let cursor_x_on_row = cursor_pin.and_then(|(vy, x)| (vy == virt_idx).then_some(x));
            let mut saved_x_on_row = saved_pin.and_then(|(vy, x)| (vy == virt_idx).then_some(x));

            let mut cols_len = if src_wrapped {
                old_cols
            } else {
                row.trim();
                row.cells.len().min(old_cols)
            };

            // Ghostty `ReflowCursor.reflowRow` (`PageList.zig:1790-1812`): non-cursor tracked
            // pins (saved cursor) in trailing blanks past destination width clamp to `dst_max`
            // and extend `cols_len` so the pin is remapped.
            let dst_x = if deferred_new_rows > 0 || pending_wrap { 0 } else { dx };
            if let Some(sx) = &mut saved_x_on_row {
                if *sx >= cols_len {
                    *sx = (*sx).min(new_cols.saturating_sub(1).saturating_sub(dst_x));
                }
                cols_len = cols_len.max(*sx + 1).min(old_cols);
            }
            if let Some(cx) = cursor_x_on_row {
                cols_len = cols_len.max(cx + 1).min(old_cols);
            }
            if cols_len == 0 && row.semantic != SemanticPrompt::Output {
                cols_len = 1;
            }

            if cols_len == 0 {
                if !src_wrap_continuation {
                    deferred_new_rows += 1;
                }
                continue;
            }

            while deferred_new_rows > 0 {
                out.push(Row::new());
                dx = 0;
                pending_wrap = false;
                deferred_new_rows -= 1;
            }

            if !src_wrap_continuation
                || (!pending_wrap && (dx == 0 || out.last().unwrap().semantic == SemanticPrompt::Output))
            {
                out.last_mut().unwrap().semantic = row.semantic;
            }

            let mut sx = 0usize;
            while sx < cols_len {
                if pending_wrap {
                    out.last_mut().unwrap().wrapped = true;
                    let mut next = Row::new();
                    next.wrap_continuation = true;
                    next.semantic = match row.semantic {
                        SemanticPrompt::Prompt => SemanticPrompt::PromptContinuation,
                        other => other,
                    };
                    out.push(next);
                    dx = 0;
                    pending_wrap = false;
                }

                let cell = row.cell(sx).cloned().unwrap_or_default();
                if cell.content == CellContent::WideSpacerHead || cell.content == CellContent::WideTail {
                    if cursor_x_on_row == Some(sx) {
                        mapped_cursor = Some((out.len() - 1, dx));
                    }
                    if saved_x_on_row == Some(sx) {
                        mapped_saved = Some((out.len() - 1, dx));
                    }
                    sx += 1;
                    continue;
                }

                let width = cell.content.width().max(1) as usize;
                if width == 2 && new_cols == 1 {
                    if cursor_x_on_row.is_some_and(|x| x == sx || x == sx + 1) {
                        mapped_cursor = Some((out.len() - 1, 0));
                    }
                    if saved_x_on_row.is_some_and(|x| x == sx || x == sx + 1) {
                        mapped_saved = Some((out.len() - 1, 0));
                    }
                    *out.last_mut().unwrap().cell_mut(0) = Cell::blank_with_bg(&cell.style);
                    dx = 0;
                    pending_wrap = true;
                    sx += 2;
                    continue;
                }

                if width == 2 && dx + 2 > new_cols {
                    // Wide glyph doesn't fit on the final column: leave an unstyled spacer head
                    // and wrap before writing it (retrying the same `sx` so pins follow).
                    if dx < new_cols {
                        *out.last_mut().unwrap().cell_mut(dx) =
                            Cell { content: CellContent::WideSpacerHead, ..Default::default() };
                    }
                    out.last_mut().unwrap().wrapped = true;
                    let mut next = Row::new();
                    next.wrap_continuation = true;
                    next.semantic = match row.semantic {
                        SemanticPrompt::Prompt => SemanticPrompt::PromptContinuation,
                        other => other,
                    };
                    out.push(next);
                    dx = 0;
                    pending_wrap = false;
                    continue;
                }

                if cursor_x_on_row == Some(sx) {
                    mapped_cursor = Some((out.len() - 1, dx));
                }
                if saved_x_on_row == Some(sx) {
                    mapped_saved = Some((out.len() - 1, dx));
                }

                let dst_row = out.last_mut().unwrap();
                let head_style = cell.style;
                let head_link = cell.hyperlink;
                *dst_row.cell_mut(dx) = cell;
                if width == 2 {
                    *dst_row.cell_mut(dx + 1) =
                        Cell { content: CellContent::WideTail, style: head_style, hyperlink: head_link };
                    if cursor_x_on_row == Some(sx + 1) {
                        mapped_cursor = Some((out.len() - 1, dx + 1));
                    }
                    if saved_x_on_row == Some(sx + 1) {
                        mapped_saved = Some((out.len() - 1, dx + 1));
                    }
                    if dx + 2 >= new_cols {
                        dx = new_cols - 1;
                        pending_wrap = true;
                    } else {
                        dx += 2;
                    }
                    sx += 2;
                } else {
                    if dx + 1 >= new_cols {
                        dx = new_cols - 1;
                        pending_wrap = true;
                    } else {
                        dx += 1;
                    }
                    sx += 1;
                }
            }

            if !src_wrapped {
                deferred_new_rows += 1;
            }
        }

        while out.len() < self.rows {
            out.push(Row::new());
        }

        let mut sb_len = out.len() - self.rows;
        let mut new_active = out.split_off(sb_len);
        let mut new_scrollback: VecDeque<Row> = out.into();

        // Preserve empty active rows beneath the cursor like Ghostty `PageList.resizeCols`
        // (only when the cursor pin landed inside the active area).
        if let Some((cy, _)) = mapped_cursor
            && cy >= sb_len
        {
            let new_cy = cy - sb_len;
            let wrapped_after = new_active
                .iter()
                .take(new_cy.min(new_active.len().saturating_sub(1)) + 1)
                .filter(|r| r.wrap_continuation)
                .count();
            let current_remaining = self.rows.saturating_sub(new_cy + 1);
            let mut req_rows = remaining_rows
                .saturating_sub(wrapped_after.saturating_sub(wrapped_before))
                .saturating_sub(current_remaining);
            while req_rows > 0 {
                let mut pushed = new_active.remove(0);
                pushed.trim();
                new_scrollback.push_back(pushed);
                new_active.push(Row::new());
                sb_len += 1;
                req_rows -= 1;
            }
        }

        if self.max_scrollback == 0 {
            new_scrollback.clear();
        } else if new_scrollback.len() > self.max_scrollback {
            let overflow = new_scrollback.len() - self.max_scrollback;
            for _ in 0..overflow {
                new_scrollback.pop_front();
            }
            self.evicted += overflow as u64;
        }

        for row in &mut new_active {
            row.trim();
            row.dirty = true;
        }

        self.cols = new_cols;
        self.scrollback = new_scrollback;
        self.active = new_active;

        if reload_pins {
            // Ghostty `Screen.cursorReload`: a pin outside the active area resets to (0, 0).
            match mapped_cursor {
                Some((cy, cx)) if cy >= sb_len => {
                    self.cursor.y = (cy - sb_len).min(self.rows - 1);
                    self.cursor.x = cx.min(new_cols - 1);
                    if self.cursor.pending_wrap && self.cursor.x < new_cols - 1 {
                        self.cursor.pending_wrap = false;
                        self.cursor.x += 1;
                    }
                }
                _ => {
                    self.cursor.x = 0;
                    self.cursor.y = 0;
                    self.cursor.pending_wrap = false;
                }
            }
            if let Some(saved) = &mut self.saved_cursor {
                match mapped_saved {
                    Some((scy, scx)) if scy >= sb_len => {
                        saved.y = (scy - sb_len).min(self.rows - 1);
                        saved.x = scx.min(new_cols - 1);
                        if saved.pending_wrap && saved.x < new_cols - 1 {
                            saved.pending_wrap = false;
                            saved.x += 1;
                        }
                    }
                    _ => {
                        saved.x = 0;
                        saved.y = 0;
                        saved.pending_wrap = false;
                    }
                }
            }
        }
        self.reset_margins();
        self.previous_char = None;
    }

    /// Height-only resize matching Ghostty `PageList.resizeWithoutReflow`:
    /// grow pulls rows from history only when `pull` is true (pre-resize cursor on bottom row),
    /// otherwise appends blanks at bottom to keep the cursor steady; shrink trims trailing blank
    /// rows (no text and no cursor/saved-cursor pin) first, then pushes top rows into history.
    ///
    /// When `defer_reload` is true (the `.lt` pre-pass before `reflow_cols_only`), returns the
    /// tracked virtual `(virt_y, x)` coordinates for `cursor` and `saved_cursor` without
    /// resetting off-screen pins yet (matching Ghostty's `PageList.resize` -> `Screen.cursorReload`).
    fn resize_rows_inner(&mut self, rows: usize, pull: bool, defer_reload: bool) -> (ResizePin, ResizePin) {
        use std::cmp::Ordering;

        let mut cursor_y: isize = self.cursor.y as isize;
        let mut saved_y: Option<isize> = self.saved_cursor.as_ref().map(|s| s.y as isize);
        let mut cursor_virt: Option<usize> = Some(self.scrollback.len() + self.cursor.y);
        let mut saved_virt: Option<usize> = self.saved_cursor.as_ref().map(|s| self.scrollback.len() + s.y);

        match rows.cmp(&self.rows) {
            Ordering::Equal => {}
            Ordering::Greater => {
                let mut add = rows - self.rows;
                while add > 0 {
                    if pull && let Some(row) = self.scrollback.pop_back() {
                        self.active.insert(0, row);
                        cursor_y += 1;
                        if let Some(sy) = &mut saved_y {
                            *sy += 1;
                        }
                    } else {
                        self.active.push(Row::new());
                    }
                    add -= 1;
                }
            }
            Ordering::Less => {
                let mut remove = self.rows - rows;
                while remove > 0 {
                    // Trim trailing blank rows (no text and holding neither cursor nor
                    // saved-cursor pin) first, matching Ghostty `PageList.trimTrailingBlankRows`.
                    let tail_idx = self.active.len() - 1;
                    let has_pin = cursor_y == tail_idx as isize || saved_y == Some(tail_idx as isize);
                    if !has_pin && !Self::row_has_text(&self.active[tail_idx]) {
                        self.active.pop();
                    } else {
                        let mut row = self.active.remove(0);
                        if self.max_scrollback > 0 {
                            row.trim();
                            if let Some(sink) = &self.scrollback_sink {
                                sink(&row);
                            }
                            self.scrollback.push_back(row);
                            if self.scrollback.len() > self.max_scrollback {
                                self.scrollback.pop_front();
                                self.evicted += 1;
                                cursor_virt = cursor_virt.and_then(|v| v.checked_sub(1));
                                saved_virt = saved_virt.and_then(|v| v.checked_sub(1));
                            }
                        } else {
                            // Alternate / zero-scrollback screen drops top row permanently.
                            cursor_virt = cursor_virt.and_then(|v| v.checked_sub(1));
                            saved_virt = saved_virt.and_then(|v| v.checked_sub(1));
                        }
                        cursor_y -= 1;
                        if let Some(sy) = &mut saved_y {
                            *sy -= 1;
                        }
                    }
                    remove -= 1;
                }
            }
        }

        for row in &mut self.active {
            row.dirty = true;
        }
        self.rows = rows;

        if !defer_reload {
            if cursor_y < 0 {
                self.cursor.x = 0;
                self.cursor.y = 0;
                self.cursor.pending_wrap = false;
            } else {
                self.cursor.y = (cursor_y as usize).min(rows - 1);
            }
            if let Some(saved) = &mut self.saved_cursor {
                if saved_y.unwrap_or(-1) < 0 {
                    saved.x = 0;
                    saved.y = 0;
                    saved.pending_wrap = false;
                } else {
                    saved.y = (saved_y.unwrap() as usize).min(rows - 1);
                }
            }
        } else {
            self.cursor.y = cursor_y.max(0).min((rows - 1) as isize) as usize;
            if let Some(saved) = &mut self.saved_cursor {
                saved.y = saved_y.unwrap_or(0).max(0).min((rows - 1) as isize) as usize;
            }
        }

        self.reset_margins();
        self.previous_char = None;
        (cursor_virt.map(|vy| (vy, self.cursor.x)), saved_virt.zip(self.saved_cursor.as_ref().map(|s| s.x)))
    }

    /// True if `row` contains any cell with text (matches Ghostty `Cell.hasTextAny`).
    fn row_has_text(row: &Row) -> bool {
        use crate::term::page::CellContent;
        row.cells
            .iter()
            .any(|c| matches!(c.content, CellContent::Char(_) | CellContent::WideChar(_) | CellContent::Cluster(_)))
    }

    /// Index of the last row with any content.
    pub fn last_used_row(&self) -> usize {
        for y in (0..self.active.len()).rev() {
            if !self.active[y].cells.is_empty() {
                return y;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::page::CellContent;

    fn put(screen: &mut Screen, y: usize, text: &str) {
        for (i, ch) in text.chars().enumerate() {
            *screen.row_mut(y).cell_mut(i) = Cell { content: CellContent::Char(ch), ..Default::default() };
        }
    }

    #[test]
    fn scrollback_sink_sees_rows_leaving_the_grid() {
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut s = Screen::new(3, 2, 10);
        let sink_seen = seen.clone();
        s.scrollback_sink = Some(Arc::new(move |row: &Row| sink_seen.lock().unwrap().push(row.text())));
        let style = Style::default();
        put(&mut s, 0, "a");
        put(&mut s, 1, "b");
        s.scroll_up(1, &style);
        assert_eq!(*seen.lock().unwrap(), vec!["a".to_string()]);
        // A margin-limited region never feeds history, nor the sink.
        s.scroll_top = 1;
        s.scroll_up(1, &style);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn scroll_up_moves_to_history() {
        let mut s = Screen::new(10, 3, 100);
        put(&mut s, 0, "aaa");
        put(&mut s, 1, "bbb");
        put(&mut s, 2, "ccc");
        s.scroll_up(1, &Style::default());
        assert_eq!(s.scrollback.len(), 1);
        assert_eq!(s.scrollback[0].text(), "aaa");
        assert_eq!(s.row(0).text(), "bbb");
        assert_eq!(s.row(2).text(), "");
    }

    #[test]
    fn scroll_region_does_not_touch_history() {
        let mut s = Screen::new(10, 4, 100);
        put(&mut s, 0, "top");
        put(&mut s, 1, "aaa");
        put(&mut s, 2, "bbb");
        put(&mut s, 3, "bot");
        s.scroll_top = 1;
        s.scroll_bottom = 2;
        s.scroll_up(1, &Style::default());
        assert_eq!(s.scrollback.len(), 0);
        assert_eq!(s.row(0).text(), "top");
        assert_eq!(s.row(1).text(), "bbb");
        assert_eq!(s.row(2).text(), "");
        assert_eq!(s.row(3).text(), "bot");
    }

    #[test]
    fn reflow_wider_unwraps() {
        let mut s = Screen::new(5, 3, 100);
        put(&mut s, 0, "abcde");
        s.row_mut(0).wrapped = true;
        put(&mut s, 1, "fgh");
        s.cursor.x = 3;
        s.cursor.y = 1;
        s.resize_reflow(10, 3);
        assert_eq!(s.row(0).text(), "abcdefgh");
        assert!(!s.row(0).wrapped);
        assert_eq!((s.cursor.x, s.cursor.y), (8, 0));
    }

    #[test]
    fn reflow_narrower_rewraps() {
        let mut s = Screen::new(10, 3, 100);
        put(&mut s, 0, "abcdefgh");
        s.cursor.x = 8;
        s.cursor.y = 0;
        s.resize_reflow(5, 3);
        assert_eq!(s.row(0).text(), "abcde");
        assert!(s.row(0).wrapped);
        assert_eq!(s.row(1).text(), "fgh");
        assert_eq!((s.cursor.x, s.cursor.y), (3, 1));
    }

    #[test]
    fn rows_grow_pulls_history() {
        let mut s = Screen::new(10, 2, 100);
        put(&mut s, 0, "aaa");
        put(&mut s, 1, "bbb");
        s.scroll_up(1, &Style::default());
        put(&mut s, 1, "ccc");
        s.cursor.y = 1;
        // history: aaa; active: bbb, ccc (cursor on bottom row -> pulls scrollback)
        s.resize_reflow(10, 3);
        assert_eq!(s.scrollback.len(), 0);
        assert_eq!(s.row(0).text(), "aaa");
        assert_eq!(s.row(1).text(), "bbb");
        assert_eq!(s.row(2).text(), "ccc");
        assert_eq!(s.cursor.y, 2);
    }

    #[test]
    fn rows_shrink_drops_blank_bottom_first() {
        let mut s = Screen::new(10, 4, 100);
        put(&mut s, 0, "aaa");
        put(&mut s, 1, "bbb");
        s.cursor.y = 1;
        s.resize_reflow(10, 2);
        assert_eq!(s.scrollback.len(), 0);
        assert_eq!(s.row(0).text(), "aaa");
        assert_eq!(s.row(1).text(), "bbb");
        assert_eq!(s.cursor.y, 1);
    }

    /// Unit contract: growing rows while cursor is above the bottom row appends blank rows below
    /// instead of pulling scrollback (keeps cursor steady, matching Ghostty `PageList`).
    #[test]
    fn rows_grow_preserves_cursor_when_not_at_bottom() {
        let mut s = Screen::new(10, 3, 100);
        put(&mut s, 0, "old");
        s.scroll_up(1, &Style::default());
        put(&mut s, 0, "cur");
        s.cursor.y = 0;
        s.resize_reflow(10, 5);
        assert_eq!(s.scrollback.len(), 1);
        assert_eq!(s.cursor.y, 0);
        assert_eq!(s.row(0).text(), "cur");
    }

    /// Unit contract: widening a screen while `cursor.pending_wrap` is set clears `pending_wrap`
    /// and advances `cursor.x` by one column off the old right edge.
    #[test]
    fn reflow_widen_advances_pending_wrap_cursor_off_right_edge() {
        let mut s = Screen::new(4, 2, 100);
        put(&mut s, 0, "abcd");
        s.cursor.x = 3;
        s.cursor.y = 0;
        s.cursor.pending_wrap = true;
        s.resize_reflow(8, 2);
        assert_eq!((s.cursor.x, s.cursor.y), (4, 0));
        assert!(!s.cursor.pending_wrap);
    }

    /// Unit contract: `resize_clamped` (used for `?7l` primary and alternate screens) keeps bottom
    /// rows when shrinking height — pushing top rows into scrollback on primary and dropping top
    /// rows on zero-scrollback alternate screens.
    #[test]
    fn resize_clamped_keeps_bottom_rows_on_primary_and_alt() {
        let mut primary = Screen::new(10, 6, 100);
        for i in 0..6 {
            put(&mut primary, i, &format!("l{}", i + 1));
        }
        primary.cursor.y = 5;
        primary.resize_clamped(10, 3);
        assert_eq!(primary.scrollback.len(), 3);
        assert_eq!(primary.row(0).text(), "l4");
        assert_eq!(primary.row(1).text(), "l5");
        assert_eq!(primary.row(2).text(), "l6");

        let mut alt = Screen::new(10, 6, 0);
        for i in 0..6 {
            put(&mut alt, i, &format!("l{}", i + 1));
        }
        alt.cursor.y = 5;
        alt.resize_clamped(10, 3);
        assert_eq!(alt.scrollback.len(), 0);
        assert_eq!(alt.row(0).text(), "l4");
        assert_eq!(alt.row(2).text(), "l6");
    }

    /// Unit contract: shrinking height past the cursor's row resets cursor to `(0, 0)` (not
    /// preserving the old column on row 0), matching Ghostty `Screen.cursorReload`.
    #[test]
    fn shrink_scrolling_cursor_off_top_resets_cursor_to_origin() {
        let mut s = Screen::new(20, 12, 100);
        for i in 0..12 {
            put(&mut s, i, &format!("line{i:02}"));
        }
        s.cursor.x = 9;
        s.cursor.y = 3;
        s.resize_reflow(20, 5);
        assert_eq!((s.cursor.x, s.cursor.y), (0, 0));
        assert!(!s.cursor.pending_wrap);
    }

    /// Unit contract: `DECSC` saved cursor is tracked and remapped through column reflow.
    #[test]
    fn reflow_tracks_saved_cursor_across_width_change() {
        let mut s = Screen::new(5, 4, 100);
        put(&mut s, 0, "abcde");
        s.row_mut(0).wrapped = true;
        put(&mut s, 1, "fgh");
        s.saved_cursor = Some(SavedCursor { x: 2, y: 1, ..Default::default() });
        s.cursor.x = 3;
        s.cursor.y = 1;
        s.resize_reflow(10, 4);
        let saved = s.saved_cursor.as_ref().unwrap();
        assert_eq!((saved.x, saved.y), (7, 0));
    }
}
