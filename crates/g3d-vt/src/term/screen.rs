//! A single terminal screen: paged cell grid, active-row directory, engine-owned
//! row identity & mutation generations (`S3`), scrollback ring, cursor, saved
//! cursor, charsets, margins, and pin-based reflow.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::term::charsets::CharsetState;
use crate::term::page::{Cell, Page, RowFlags, RowView, SemanticPrompt, WideTag, default_page_rows};
use crate::term::style::Style;

/// DECSCUSR cursor styles.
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

/// Active cursor state on a screen.
#[derive(Clone, Debug, Default)]
pub struct Cursor {
    pub x: usize,
    pub y: usize,
    pub style: Style,
    /// Last printed character filled the right margin; the *next* printable
    /// char wraps (unless cursor moves first).
    pub pending_wrap: bool,
}

/// Everything `DECSC` saves: position, pen, charsets, origin mode, pending wrap.
#[derive(Clone, Debug, Default)]
pub struct SavedCursor {
    pub x: usize,
    pub y: usize,
    pub style: Style,
    pub pending_wrap: bool,
    pub origin: bool,
    pub charsets: CharsetState,
}

/// Receives every row as it leaves the active grid for scrollback, in order, on
/// the thread that feeds the terminal.
pub type ScrollbackSink = Arc<dyn Fn(RowView<'_>) + Send + Sync>;

/// Virtual `(row_index, col)` tracked across a two-step shrink-then-reflow resize.
type ResizePin = Option<(usize, usize)>;

/// Scroll activity accumulated on a [`Screen`] since the last snapshot sync.
#[derive(Clone, Debug, Default)]
pub struct PendingScroll {
    /// Rows scrolled off row `0` (`scroll_top == 0 && full_width_margins()`,
    /// excluding `CSI M` line deletions).
    pub scrolled_top: u32,
    /// True if at least one full-screen upward scroll (`0..rows`, full width,
    /// not `CSI M`) occurred since the last sync.
    pub saw_full_screen_up: bool,
    /// True if any margin-bounded scroll (`DECSTBM` / `DECSLRM`), downward
    /// scroll (`RI` / `CSI T` / `CSI L`), or `CSI M` line deletion occurred.
    pub saw_margin_scroll: bool,
    /// Per-row half-open column span `(lo, hi)` (`lo < hi`) of cells moved by
    /// margin/downward/delete-line scrolls since the last sync.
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

/// Cached resolved `style_id` for `cursor.style` on one page so hot-path ASCII
/// runs avoid re-interning the same style on every write. Validated by the page's
/// monotonic `styles.epoch` (`D2d`) so compaction always invalidates stale ids.
#[derive(Clone, Copy, Debug, Default)]
struct StyleCache {
    style: Style,
    page_idx: u32,
    style_epoch: u64,
    style_id: u16,
    valid: bool,
}

/// One terminal screen buffer (primary or alternate).
///
/// Storage invariant:
/// - When `max_scrollback == 0`: `pages` holds exactly one page of `rows` rows,
///   and `active_map[y]` is a permutation `(0, phys_row)` rotated in place on
///   full-width scrolls with zero allocations.
/// - When `max_scrollback > 0`: `pages` stores `total_rows` rows in exact linear
///   order (`0..scrollback_len` = scrollback oldest-first, `scrollback_len..total_rows`
///   = active `0..rows`), with `active_map[0..rows]` indexing the tail `rows` in O(1),
///   and a 1-slot `recycled_page` keeping steady-state scrolling zero-allocation.
pub struct Screen {
    pub cols: usize,
    pub rows: usize,

    pub(crate) pages: VecDeque<Page>,
    recycled_page: Option<Page>,
    /// O(1) active row directory: `active_map[y] = (page_idx, phys_row)`.
    active_map: Vec<(u32, u16)>,
    total_rows: usize,
    page_cap_rows: usize,

    pub max_scrollback: usize,
    /// Rows ever evicted off the front of scrollback.
    pub evicted: u64,

    /// Engine-owned monotonic row identity counter (`S3`/`D4`, shared across
    /// primary, alternate, and `RIS` resets inside a [`crate::Terminal`]).
    next_row_id: Arc<AtomicU64>,
    /// Per-active-row mutation generation (`S3`, active viewport only).
    active_row_gen: Vec<u64>,
    gen_counter: Arc<AtomicU64>,

    style_cache: StyleCache,

    pub cursor: Cursor,
    pub saved_cursor: Option<SavedCursor>,
    pub charsets: CharsetState,

    /// Scroll region, 0-based inclusive.
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    /// Left/right margins (DECSLRM), 0-based inclusive.
    pub left_margin: usize,
    pub right_margin: usize,

    /// Grapheme-cluster state for mode 2027.
    pub previous_char: Option<(usize, usize)>,

    /// Scroll tracking accumulated between viewer snapshot syncs.
    pub pending_scroll: PendingScroll,

    /// See [`ScrollbackSink`]; none by default.
    pub scrollback_sink: Option<ScrollbackSink>,
}

fn choose_page_cap(cols: usize, rows: usize, max_scrollback: usize) -> usize {
    if max_scrollback == 0 {
        rows.max(1)
    } else {
        // Keep pages <= 64 KiB and small enough that a small scrollback ring can
        // reclaim pages cleanly without holding excessive idle slack.
        let def = default_page_rows(cols);
        def.min(max_scrollback.max(rows).max(16))
    }
}

impl Screen {
    pub fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        Self::with_counters(cols, rows, max_scrollback, Arc::new(AtomicU64::new(1)), Arc::new(AtomicU64::new(1)))
    }

    /// Construct a screen sharing terminal-wide monotonic `row_id` and `row_gen`
    /// counters (`D4`) so ids never alias across primary, alternate, or `RIS`.
    pub(crate) fn with_counters(
        cols: usize,
        rows: usize,
        max_scrollback: usize,
        next_row_id: Arc<AtomicU64>,
        gen_counter: Arc<AtomicU64>,
    ) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let page_cap_rows = choose_page_cap(cols, rows, max_scrollback);

        let mut pages = VecDeque::new();
        let mut active_map = Vec::with_capacity(rows);
        let mut active_row_gen = Vec::with_capacity(rows);
        let init_gen = gen_counter.fetch_add(1, Ordering::Relaxed);
        let default_style = Style::default();

        let mut remaining = rows;
        while remaining > 0 {
            let cap = if max_scrollback == 0 { rows } else { page_cap_rows };
            let mut page = Page::new(cols, cap);
            let pidx = pages.len() as u32;
            let take = remaining.min(cap);
            for _ in 0..take {
                let rid = next_row_id.fetch_add(1, Ordering::Relaxed);
                let phys = page.push_blank_row(rid, &default_style);
                active_map.push((pidx, phys));
                active_row_gen.push(init_gen);
            }
            pages.push_back(page);
            remaining -= take;
        }

        Self {
            cols,
            rows,
            pages,
            recycled_page: None,
            active_map,
            total_rows: rows,
            page_cap_rows,
            max_scrollback,
            evicted: 0,
            next_row_id,
            active_row_gen,
            gen_counter,
            style_cache: StyleCache::default(),
            cursor: Cursor::default(),
            saved_cursor: None,
            charsets: CharsetState::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            left_margin: 0,
            right_margin: cols - 1,
            previous_char: None,
            pending_scroll: PendingScroll { margin_moved_cols: vec![(0, 0); rows], ..Default::default() },
            scrollback_sink: None,
        }
    }

    #[inline]
    fn alloc_row_id(&self) -> u64 {
        self.next_row_id.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn next_gen(&self) -> u64 {
        self.gen_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Bump active row `y`'s generation (`S3`) and mark its `RowFlags::DIRTY` bit.
    #[inline]
    pub fn touch_row(&mut self, y: usize) {
        if y < self.rows {
            let g = self.next_gen();
            self.active_row_gen[y] = g;
            let (pidx, phys) = self.active_map[y];
            self.pages[pidx as usize].meta_mut(phys).flags.set(RowFlags::DIRTY, true);
        }
    }

    /// Engine-owned monotonic row identity for active row `y` (`S3`).
    #[inline]
    pub fn row_id(&self, y: usize) -> u64 {
        let (pidx, phys) = self.active_map[y];
        self.pages[pidx as usize].meta(phys).row_id
    }

    /// Engine-owned mutation generation for active row `y` (`S3`).
    #[inline]
    pub fn row_gen(&self, y: usize) -> u64 {
        self.active_row_gen[y]
    }

    /// Total rows stored (scrollback + active).
    #[inline]
    pub fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// Number of rows currently in scrollback (`total_rows - rows`).
    #[inline]
    pub fn scrollback_len(&self) -> usize {
        self.total_rows.saturating_sub(self.rows)
    }

    /// Unified read-only view of active viewport row `y` (`0..rows`, `S6`).
    #[inline]
    pub fn viewport_row(&self, y: usize) -> RowView<'_> {
        let (pidx, phys) = self.active_map[y];
        RowView::new(&self.pages[pidx as usize], phys, self.active_row_gen[y])
    }

    /// Unified read-only view of scrollback row `sb_y` (`0..scrollback_len()`, `S6`).
    pub fn scrollback_row(&self, sb_y: usize) -> RowView<'_> {
        debug_assert!(sb_y < self.scrollback_len());
        let (pidx, phys) = self.locate_linear_row(sb_y);
        RowView::new(&self.pages[pidx], phys, 0)
    }

    /// Unified read-only view of screen row `screen_y` (`0..total_rows()`, where
    /// `0..scrollback_len` is scrollback and `scrollback_len..total_rows` is active, `S6`).
    #[inline]
    pub fn screen_row(&self, screen_y: usize) -> RowView<'_> {
        let sb = self.scrollback_len();
        if screen_y >= sb {
            self.viewport_row(screen_y - sb)
        } else {
            let (pidx, phys) = self.locate_linear_row(screen_y);
            RowView::new(&self.pages[pidx], phys, 0)
        }
    }

    /// Visit screen rows `start_y..=end_y` (clamped to `0..total_rows()`) in strict O(N) linear
    /// time without re-scanning pages per row.
    pub fn for_each_screen_row(&self, start_y: usize, end_y: usize, mut f: impl FnMut(usize, RowView<'_>)) {
        if self.total_rows == 0 || start_y >= self.total_rows || start_y > end_y {
            return;
        }
        let end_y = end_y.min(self.total_rows - 1);
        let sb = self.scrollback_len();
        if self.max_scrollback == 0 || start_y >= sb {
            for sy in start_y..=end_y {
                f(sy, self.viewport_row(sy - sb));
            }
            return;
        }
        let mut sy = 0usize;
        for page in &self.pages {
            let len = page.len_rows();
            let page_end = sy + len;
            if page_end <= start_y {
                sy = page_end;
                continue;
            }
            let from = start_y.saturating_sub(sy);
            let to = (end_y + 1 - sy).min(len);
            let start_phys = usize::from(page.start_row);
            for off in from..to {
                let cur_sy = sy + off;
                let rg = if cur_sy >= sb { self.active_row_gen[cur_sy - sb] } else { 0 };
                f(cur_sy, RowView::new(page, (start_phys + off) as u16, rg));
            }
            sy = page_end;
            if sy > end_y {
                break;
            }
        }
    }

    /// Find the current screen row index (`0..total_rows()`) whose `row_id` equals `target`,
    /// or `None` if that row has been evicted or replaced.
    pub fn find_row_id(&self, target: u64) -> Option<usize> {
        let sb = self.scrollback_len();
        // Check active viewport rows first (O(rows)).
        for y in 0..self.rows {
            if self.row_id(y) == target {
                return Some(sb + y);
            }
        }
        if sb == 0 {
            return None;
        }
        // Scan scrollback pages in linear order.
        let mut linear = 0usize;
        for page in &self.pages {
            let len = usize::from(page.len_rows);
            let start = usize::from(page.start_row);
            let take = len.min(sb.saturating_sub(linear));
            for i in 0..take {
                if page.meta((start + i) as u16).row_id == target {
                    return Some(linear + i);
                }
            }
            linear += take;
            if linear >= sb {
                break;
            }
        }
        None
    }

    /// Update `max_scrollback` and evict oldest scrollback rows if currently above the new cap.
    pub fn set_max_scrollback(&mut self, max: usize) {
        if self.max_scrollback == max {
            return;
        }
        // When transitioning between `sb == 0` (single-page permutation ring) and `sb > 0`
        // (linear page ring), rebuild via `resize_clamped` at the same dimensions if needed so
        // the linear page invariant holds strictly.
        let was_zero = self.max_scrollback == 0;
        let now_zero = max == 0;
        self.max_scrollback = max;
        if was_zero != now_zero {
            let (c, r) = (self.cols, self.rows);
            let saved = self.saved_cursor.clone();
            let cursor = self.cursor.clone();
            let margins = (self.scroll_top, self.scroll_bottom, self.left_margin, self.right_margin);
            let charsets = self.charsets.clone();
            self.resize_clamped(c, r);
            self.cursor = cursor;
            self.saved_cursor = saved;
            self.scroll_top = margins.0;
            self.scroll_bottom = margins.1;
            self.left_margin = margins.2;
            self.right_margin = margins.3;
            self.charsets = charsets;
            return;
        }
        let max_total = self.rows.saturating_add(max);
        if self.total_rows > max_total {
            self.prune_scrollback_excess();
        }
    }

    /// Approximate heap bytes owned by this screen's pages, active map, and generation table.
    pub fn memory_usage_bytes(&self) -> usize {
        let pages: usize = self.pages.iter().map(Page::memory_usage_bytes).sum();
        let recycled = self.recycled_page.as_ref().map_or(0, Page::memory_usage_bytes);
        pages
            + recycled
            + self.active_map.capacity() * std::mem::size_of::<(u32, u16)>()
            + self.active_row_gen.capacity() * std::mem::size_of::<u64>()
    }

    /// Reinitialize storage for [`crate::term::snapshot::decode_snapshot`].
    pub(crate) fn reset_for_snapshot(&mut self, cols: usize, rows: usize, max_scrollback: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let page_cap_rows = choose_page_cap(cols, rows, max_scrollback);
        let cap_rows = if max_scrollback == 0 { rows } else { page_cap_rows };
        let mut page = Page::new(cols, cap_rows);
        page.len_rows = 0;
        self.pages.clear();
        self.pages.push_back(page);
        self.recycled_page = None;
        self.active_map = vec![(0, 0); rows];
        self.active_row_gen = vec![1; rows];
        self.total_rows = 0;
        self.cols = cols;
        self.rows = rows;
        self.page_cap_rows = page_cap_rows;
        self.max_scrollback = max_scrollback;
        self.style_cache.valid = false;
        self.pending_scroll = PendingScroll { margin_moved_cols: vec![(0, 0); rows], ..Default::default() };
    }

    /// Append one decoded snapshot row (`row_idx` in `0..total`) into `self`, populating
    /// scrollback + active rows in exact linear order and preserving exact [`RowFlags`]
    /// (`BLANK`, `HAS_WIDE`, `HAS_STYLES`, `HAS_CLUSTERS`, `HAS_HYPERLINKS`, `WRAPPED`,
    /// `WRAP_CONTINUATION`) so post-restore erase, scroll recycle, wide repair, and reflow
    /// match a live screen bit-for-bit (`V1`/`V2`).
    pub(crate) fn write_snapshot_row(
        &mut self,
        row_idx: usize,
        total: usize,
        row_id: u64,
        saved_flags: u8,
        semantic: SemanticPrompt,
        cells: &[(Cell, Style, Option<String>, u32)],
    ) {
        let (pidx, phys) = if self.max_scrollback == 0 {
            let p = &mut self.pages[0];
            let phys = p.len_rows;
            if usize::from(phys) < usize::from(p.cap_rows) {
                p.len_rows += 1;
            }
            (0usize, phys.min(p.cap_rows.saturating_sub(1)))
        } else {
            let need_new = self
                .pages
                .back()
                .is_none_or(|p| usize::from(p.start_row) + usize::from(p.len_rows) >= usize::from(p.cap_rows));
            if need_new {
                let cap_rows = self.page_cap_rows.max(self.rows);
                self.pages.push_back(Page::new(self.cols, cap_rows));
            }
            let pidx = self.pages.len() - 1;
            let p = &mut self.pages[pidx];
            let phys = p.start_row + p.len_rows;
            p.len_rows += 1;
            (pidx, phys)
        };

        let p = &mut self.pages[pidx];
        p.init_blank_phys_row(phys, row_id, &Style::default());
        let mut has_styles = false;
        let mut has_clusters = false;
        let mut has_links = false;
        let mut has_wide = false;
        let mut has_non_default = false;
        // Arm flags before writing cells (`D2`).
        p.meta_mut(phys).flags.set(RowFlags::HAS_STYLES | RowFlags::HAS_CLUSTERS, true);

        for (x, (cell, st, cluster, lid)) in cells.iter().enumerate() {
            if x >= self.cols {
                break;
            }
            let sid = if st.is_default() {
                0
            } else {
                has_styles = true;
                p.intern_style(*st)
            };
            let content = if let Some(cl) = cluster {
                if let Some(cid) = p.insert_cluster_str(cl) {
                    has_clusters = true;
                    crate::term::page::CLUSTER_BASE + cid
                } else {
                    0
                }
            } else {
                cell.content
            };
            let wide = cell.wide_tag();
            if wide != WideTag::Narrow {
                has_wide = true;
            }
            let meta = (wide as u16)
                | if *lid != 0 { Cell::HAS_HYPERLINK } else { 0 }
                | if cell.is_protected() { Cell::PROTECTED } else { 0 };
            let c = Cell { content, style_id: sid, meta };
            if !c.is_default() {
                has_non_default = true;
            }
            if *lid != 0 {
                p.set_hyperlink(phys, x as u16, *lid);
                has_links = true;
            }
            p.row_cells_mut(phys)[x] = c;
        }
        let m = p.meta_mut(phys);
        m.row_id = row_id;
        m.flags.set(RowFlags::WRAPPED, (saved_flags & RowFlags::WRAPPED) != 0);
        m.flags.set(RowFlags::WRAP_CONTINUATION, (saved_flags & RowFlags::WRAP_CONTINUATION) != 0);
        // Any non-default cell clears `BLANK` unconditionally; for empty rows, preserve the
        // exact serialized `BLANK` flag so `ED 22` (`last_used_row`) matches live state.
        let is_blank = !has_non_default && (saved_flags & RowFlags::BLANK) != 0;
        m.flags.set(RowFlags::BLANK, is_blank);
        m.flags.set(RowFlags::HAS_WIDE, has_wide);
        m.flags.set(RowFlags::HAS_STYLES, has_styles);
        m.flags.set(RowFlags::HAS_CLUSTERS, has_clusters);
        m.flags.set(RowFlags::HAS_HYPERLINKS, has_links);
        m.flags.set(RowFlags::DIRTY, true);
        m.semantic = semantic;

        self.total_rows = self.total_rows.saturating_add(1);
        let sb = total.saturating_sub(self.rows);
        if row_idx >= sb {
            let active_y = row_idx - sb;
            if active_y < self.rows {
                self.active_map[active_y] = (pidx as u32, phys);
                self.active_row_gen[active_y] = 1;
            }
        }
    }

    /// Locate logical row `idx` in `0..self.total_rows` inside `self.pages`.
    fn locate_linear_row(&self, mut idx: usize) -> (usize, u16) {
        if self.max_scrollback == 0 {
            let (pidx, phys) = self.active_map[idx];
            return (pidx as usize, phys);
        }
        // Fast O(1) jump when pages have uniform `page_cap_rows` after page 0.
        if let Some(first) = self.pages.front() {
            let first_len = first.len_rows();
            if idx < first_len {
                return (0, first.start_row + idx as u16);
            }
            let after_first = idx - first_len;
            let cand_page = 1 + after_first / self.page_cap_rows;
            let cand_off = after_first % self.page_cap_rows;
            if cand_page < self.pages.len() {
                let p = &self.pages[cand_page];
                // Verify all intermediate pages were full-sized (fast check: start_row == 0 and len == cap for inner pages).
                if p.start_row == 0 && cand_off < p.len_rows() {
                    let expected_before = first_len + (cand_page - 1) * self.page_cap_rows;
                    if expected_before <= idx && idx < expected_before + p.len_rows() && self.pages.len() > 1 {
                        // Guard: pages may have mixed capacities only after resize/clear; verify quickly if small.
                        if self.all_middle_pages_uniform(cand_page) {
                            return (cand_page, cand_off as u16);
                        }
                    }
                }
            }
        }
        for (pidx, page) in self.pages.iter().enumerate() {
            let len = page.len_rows();
            if idx < len {
                return (pidx, page.start_row + idx as u16);
            }
            idx -= len;
        }
        panic!("locate_linear_row out of bounds");
    }

    #[inline]
    fn all_middle_pages_uniform(&self, up_to: usize) -> bool {
        let cap = self.page_cap_rows;
        for i in 1..up_to {
            let p = &self.pages[i];
            if p.len_rows() != cap || p.start_row != 0 {
                return false;
            }
        }
        true
    }

    /// Direct internal lookup of active row `y` -> `(&mut Page, phys_row)`.
    #[inline]
    pub(crate) fn active_page_row_mut(&mut self, y: usize) -> (&mut Page, u16) {
        let (pidx, phys) = self.active_map[y];
        (&mut self.pages[pidx as usize], phys)
    }

    #[inline]
    pub(crate) fn active_page_row(&self, y: usize) -> (&Page, u16) {
        let (pidx, phys) = self.active_map[y];
        (&self.pages[pidx as usize], phys)
    }

    /// Intern `style` on the page holding active row `y`, using the 1-entry cache
    /// validated by `page.styles.epoch` (`D2d`) so compaction never aliases ids.
    #[inline]
    pub(crate) fn intern_style_for_row(&mut self, y: usize, style: Style) -> u16 {
        if style.is_default() {
            return 0;
        }
        let pidx = self.active_map[y].0;
        let page = &mut self.pages[pidx as usize];
        let epoch = page.styles.epoch;
        if self.style_cache.valid
            && self.style_cache.page_idx == pidx
            && self.style_cache.style_epoch == epoch
            && self.style_cache.style == style
        {
            return self.style_cache.style_id;
        }
        let sid = page.intern_style(style);
        self.style_cache =
            StyleCache { style, page_idx: pidx, style_epoch: page.styles.epoch, style_id: sid, valid: true };
        sid
    }

    /// Clear active row `y` in place (preserving `row_id`, bumping `row_gen`; resets
    /// `wrapped`, `wrap_continuation`, and `semantic` — used by `ED` `clearRows`).
    pub fn clear_active_row(&mut self, y: usize, style: &Style) {
        let (pidx, phys) = self.active_map[y];
        self.pages[pidx as usize].clear_phys_row_in_place(phys, style);
        self.style_cache.valid = false;
        let g = self.next_gen();
        self.active_row_gen[y] = g;
    }

    /// Clear all cells of active row `y` in place for `EL 0`/`EL 2`, preserving `row_id`,
    /// `wrap_continuation`, and `semantic` (matching Ghostty `eraseLine` -> `clearCells`).
    pub fn erase_active_row_cells(&mut self, y: usize, style: &Style) {
        let (pidx, phys) = self.active_map[y];
        let page = &mut self.pages[pidx as usize];
        let prev_wc = page.meta(phys).wrap_continuation();
        let prev_sem = page.meta(phys).semantic;
        page.clear_phys_row_in_place(phys, style);
        let m = page.meta_mut(phys);
        m.flags.set(RowFlags::WRAP_CONTINUATION, prev_wc);
        m.semantic = prev_sem;
        self.style_cache.valid = false;
        let g = self.next_gen();
        self.active_row_gen[y] = g;
    }

    /// Clear all active rows in place (`ED 2`).
    pub fn clear_all_active(&mut self, style: &Style) {
        for y in 0..self.rows {
            let (pidx, phys) = self.active_map[y];
            self.pages[pidx as usize].clear_phys_row_in_place(phys, style);
            let g = self.next_gen();
            self.active_row_gen[y] = g;
        }
        self.style_cache.valid = false;
    }

    /// Clear all scrollback rows (`CSI 3 J`), keeping the active viewport intact.
    pub fn clear_scrollback(&mut self) {
        let sb = self.scrollback_len();
        if sb == 0 {
            return;
        }
        self.evicted += sb as u64;
        // Trim `sb` rows off the front of `self.pages`.
        let mut to_drop = sb;
        let mut popped_pages = 0u32;
        while to_drop > 0 {
            let front_len = self.pages[0].len_rows();
            if to_drop >= front_len {
                to_drop -= front_len;
                let mut p = self.pages.pop_front().unwrap();
                if self.recycled_page.is_none() && p.cols() == self.cols && p.cap_rows() == self.page_cap_rows {
                    p.reset_in_place();
                    self.recycled_page = Some(p);
                }
                popped_pages += 1;
            } else {
                self.pages[0].start_row += to_drop as u16;
                self.pages[0].len_rows -= to_drop as u16;
                to_drop = 0;
            }
        }
        if popped_pages > 0 {
            for (pidx, _) in &mut self.active_map {
                *pidx -= popped_pages;
            }
        }
        self.total_rows = self.rows;
        self.style_cache.valid = false;
    }

    /// True if horizontal margins span the entire grid.
    #[inline]
    pub fn full_width_margins(&self) -> bool {
        self.left_margin == 0 && self.right_margin + 1 == self.cols
    }

    /// Reset scroll and horizontal margins to the full grid.
    pub fn reset_margins(&mut self) {
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.left_margin = 0;
        self.right_margin = self.cols - 1;
    }

    // ------------------------------------------------------------------
    // PageRing tail allocation / front pruning / cross-page row copying
    // ------------------------------------------------------------------

    /// Allocate one new blank row at the tail of `self.pages` (zero-alloc when
    /// tail page has capacity or `recycled_page` is warm).
    fn alloc_tail_row(&mut self, style: &Style) -> (u32, u16) {
        let rid = self.alloc_row_id();
        if let Some(tail) = self.pages.back_mut()
            && tail.has_tail_capacity()
        {
            let phys = tail.push_blank_row(rid, style);
            return ((self.pages.len() - 1) as u32, phys);
        }
        let mut page = match self.recycled_page.take() {
            Some(p) if p.cols() == self.cols && p.cap_rows() == self.page_cap_rows => p,
            _ => Page::new(self.cols, self.page_cap_rows),
        };
        let phys = page.push_blank_row(rid, style);
        self.pages.push_back(page);
        self.style_cache.valid = false;
        ((self.pages.len() - 1) as u32, phys)
    }

    /// Enforce `scrollback_len <= max_scrollback` by pruning oldest rows from `pages[0]`,
    /// stashing any emptied front page into `self.recycled_page` for zero-alloc reuse.
    fn prune_scrollback_excess(&mut self) {
        let limit = self.max_scrollback + self.rows;
        if self.total_rows <= limit {
            return;
        }
        let mut excess = self.total_rows - limit;
        let mut popped_pages = 0u32;
        while excess > 0 {
            let front_len = self.pages[0].len_rows();
            if excess >= front_len {
                excess -= front_len;
                self.total_rows -= front_len;
                self.evicted += front_len as u64;
                let mut p = self.pages.pop_front().unwrap();
                if self.recycled_page.is_none() && p.cols() == self.cols && p.cap_rows() == self.page_cap_rows {
                    p.reset_in_place();
                    self.recycled_page = Some(p);
                }
                popped_pages += 1;
            } else {
                self.pages[0].start_row += excess as u16;
                self.pages[0].len_rows -= excess as u16;
                self.total_rows -= excess;
                self.evicted += excess as u64;
                excess = 0;
            }
        }
        if popped_pages > 0 {
            for (pidx, _) in &mut self.active_map {
                *pidx -= popped_pages;
            }
            self.style_cache.valid = false;
        }
    }

    /// Copy full row content + metadata (preserving `row_id`) from `src` to `dst`
    /// (which may live on the same or different pages).
    fn copy_row_full(&mut self, src: (u32, u16), dst: (u32, u16)) {
        if src == dst {
            return;
        }
        if src.0 == dst.0 {
            // Same-page zero-alloc copy!
            self.pages[src.0 as usize].copy_row_within(src.1, dst.1);
            return;
        }

        // Cross-page copy (`D2c`): arm `HAS_STYLES | HAS_CLUSTERS` on `dst` and write
        // each translated cell straight into `dp` before translating the next cell so
        // mid-row compaction always sees and remaps already-copied cells `0..x`.
        let cols = self.cols;
        let src_meta = *self.pages[src.0 as usize].meta(src.1);
        let src_cells: Vec<Cell> = self.pages[src.0 as usize].row_cells(src.1).to_vec();
        let mut src_styles: Vec<Style> = vec![Style::default(); cols];
        let mut src_clusters: Vec<Option<String>> = vec![None; cols];
        let mut src_links: Vec<u32> = vec![0; cols];
        {
            let sp = &self.pages[src.0 as usize];
            for (x, &cell) in src_cells.iter().enumerate() {
                if cell.style_id != 0 {
                    src_styles[x] = sp.styles.get(cell.style_id);
                }
                if let Some(cid) = cell.cluster_id()
                    && let Some(txt) = sp.clusters.get(cid)
                {
                    src_clusters[x] = Some(txt.to_owned());
                }
                if cell.has_hyperlink() {
                    src_links[x] = sp.get_hyperlink(src.1, x as u16);
                }
            }
        }
        let dp = &mut self.pages[dst.0 as usize];
        if dp.meta(dst.1).flags.has(RowFlags::HAS_HYPERLINKS) && !dp.links.is_empty() {
            dp.clear_row_links(dst.1);
        }
        dp.row_cells_mut(dst.1).fill(Cell::DEFAULT);
        dp.meta_mut(dst.1).flags.set(RowFlags::HAS_STYLES | RowFlags::HAS_CLUSTERS, true);
        for (x, &orig) in src_cells.iter().enumerate() {
            let mut c = orig;
            if c.style_id != 0 {
                c.style_id = dp.intern_style(src_styles[x]);
            }
            if let Some(txt) = &src_clusters[x] {
                if let Some(new_cid) = dp.insert_cluster_str(txt) {
                    c.content = crate::term::page::CLUSTER_BASE + new_cid;
                } else {
                    c.content = 0;
                }
            }
            let lid = src_links[x];
            if lid != 0 {
                dp.set_hyperlink(dst.1, x as u16, lid);
                c.set_hyperlink(true);
            } else {
                c.set_hyperlink(false);
            }
            dp.row_cells_mut(dst.1)[x] = c;
        }
        let mut m = src_meta;
        m.flags.set(RowFlags::DIRTY, true);
        *dp.meta_mut(dst.1) = m;
        self.style_cache.valid = false;
    }

    /// Copy column span `l..=r` from `src` row into `dst` row (used by margin-limited scroll).
    fn copy_row_span(&mut self, src: (u32, u16), dst: (u32, u16), l: usize, r: usize) {
        let span_len = r + 1 - l;
        let src_cells: Vec<Cell> = self.pages[src.0 as usize].row_cells(src.1)[l..=r].to_vec();
        let same_page = src.0 == dst.0;
        let mut src_styles: Vec<Style> = if same_page { Vec::new() } else { vec![Style::default(); span_len] };
        let mut src_clusters: Vec<Option<String>> = if same_page { Vec::new() } else { vec![None; span_len] };
        let mut src_links: Vec<u32> = vec![0; span_len];
        {
            let sp = &self.pages[src.0 as usize];
            for (i, &cell) in src_cells.iter().enumerate() {
                if !same_page && cell.style_id != 0 {
                    src_styles[i] = sp.styles.get(cell.style_id);
                }
                if !same_page
                    && let Some(cid) = cell.cluster_id()
                    && let Some(txt) = sp.clusters.get(cid)
                {
                    src_clusters[i] = Some(txt.to_owned());
                }
                if cell.has_hyperlink() {
                    src_links[i] = sp.get_hyperlink(src.1, (l + i) as u16);
                }
            }
        }
        let dp = &mut self.pages[dst.0 as usize];
        let dst_had_links = dp.meta(dst.1).flags.has(RowFlags::HAS_HYPERLINKS);
        // Arm `HAS_STYLES | HAS_CLUSTERS` BEFORE interning into `dst` so mid-span compaction
        // marks every already-written cell as live (`D2c`).
        if !same_page {
            dp.meta_mut(dst.1).flags.set(RowFlags::HAS_STYLES | RowFlags::HAS_CLUSTERS, true);
        }
        let mut any_style = dp.meta(dst.1).flags.has(RowFlags::HAS_STYLES);
        let mut any_cluster = dp.meta(dst.1).flags.has(RowFlags::HAS_CLUSTERS);
        let mut any_wide = false;
        let mut any_non_default = false;
        for (i, orig) in src_cells.into_iter().enumerate() {
            let x = l + i;
            let mut c = orig;
            if !same_page {
                if c.style_id != 0 {
                    c.style_id = dp.intern_style(src_styles[i]);
                }
                if let Some(txt) = &src_clusters[i] {
                    if let Some(new_cid) = dp.insert_cluster_str(txt) {
                        c.content = crate::term::page::CLUSTER_BASE + new_cid;
                    } else {
                        c.content = 0;
                    }
                }
            }
            let prev_had_link = dp.row_cells(dst.1)[x].has_hyperlink();
            let lid = src_links[i];
            if lid != 0 {
                c.set_hyperlink(true);
                dp.set_hyperlink(dst.1, x as u16, lid);
            } else {
                c.set_hyperlink(false);
                if dst_had_links && prev_had_link {
                    dp.set_hyperlink(dst.1, x as u16, 0);
                }
            }
            dp.row_cells_mut(dst.1)[x] = c;
            if c.style_id != 0 {
                any_style = true;
            }
            if c.is_cluster() {
                any_cluster = true;
            }
            if c.is_wide_head() || c.is_wide_tail() || c.is_spacer_head() {
                any_wide = true;
            }
            if !c.is_default() {
                any_non_default = true;
            }
        }
        let meta = dp.meta_mut(dst.1);
        meta.flags.set(RowFlags::DIRTY, true);
        if any_style {
            meta.flags.set(RowFlags::HAS_STYLES, true);
        }
        if any_cluster {
            meta.flags.set(RowFlags::HAS_CLUSTERS, true);
        }
        if any_wide {
            meta.flags.set(RowFlags::HAS_WIDE, true);
        }
        if any_non_default {
            meta.flags.set(RowFlags::BLANK, false);
        }
        self.style_cache.valid = false;
    }

    // ------------------------------------------------------------------
    // Scrolling
    // ------------------------------------------------------------------

    /// Scroll up inside `scroll_top..=scroll_bottom` from `IND`/`LF`/`printWrap`
    /// (preserves `row.wrapped`, matching Ghostty `Terminal.index`).
    pub fn scroll_up_index(&mut self, count: usize, style: &Style) {
        self.scroll_up_inner(count, style, false, false);
    }

    /// Scroll the scroll region up by `count` (`CSI S` `SU`).
    pub fn scroll_up(&mut self, count: usize, style: &Style) {
        self.scroll_up_inner(count, style, false, true);
    }

    /// Scroll up for `CSI M` (`DL`, delete lines): shifts `scroll_top..=scroll_bottom`
    /// upward without feeding scrollback and clears soft-wrap flags on full-width shifts.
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
            let to_history = !is_delete_lines && self.scroll_top == 0 && self.max_scrollback > 0;
            if to_history {
                let full_screen = self.scroll_bottom + 1 == self.rows;
                for _ in 0..count {
                    if let Some(sink) = self.scrollback_sink.clone() {
                        sink(self.viewport_row(0));
                    }
                    let new_slot = self.alloc_tail_row(style);
                    self.total_rows += 1;
                    if full_screen {
                        self.active_map.rotate_left(1);
                        self.active_map[self.rows - 1] = new_slot;
                        self.active_row_gen.rotate_left(1);
                        let g = self.next_gen();
                        self.active_row_gen[self.rows - 1] = g;
                    } else {
                        // Top-anchored scroll region with fixed bottom status rows: keep `pages`
                        // in strict logical order by sliding fixed rows down 1 physical slot.
                        let bot = self.scroll_bottom;
                        let fixed = self.rows - 1 - bot;
                        // active_map shifts left by 1 globally, then copy fixed status rows down 1.
                        let old_slots: Vec<(u32, u16)> = self.active_map.clone();
                        let old_gens: Vec<u64> = self.active_row_gen.clone();
                        self.active_map.rotate_left(1);
                        self.active_map[self.rows - 1] = new_slot;
                        for k in (0..fixed).rev() {
                            let src_y = bot + 1 + k;
                            let src_slot = old_slots[src_y];
                            let dst_slot = self.active_map[src_y];
                            self.copy_row_full(src_slot, dst_slot);
                            self.active_row_gen[src_y] = old_gens[src_y];
                        }
                        // Active rows `0..bot` shifted up; `bot` is newly blank.
                        self.active_row_gen[..bot].copy_from_slice(&old_gens[1..=bot]);
                        let rid = self.alloc_row_id();
                        let (bpidx, bphys) = self.active_map[bot];
                        self.pages[bpidx as usize].init_blank_phys_row(bphys, rid, style);
                        let g = self.next_gen();
                        self.active_row_gen[bot] = g;
                    }
                    self.prune_scrollback_excess();
                }
            } else if self.max_scrollback == 0 {
                // Single-page ring mode: zero-alloc permutation rotation!
                let clear_wrap = is_delete_lines
                    || (clear_subregion_wrap && (self.scroll_top > 0 || self.scroll_bottom + 1 < self.rows));
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                if clear_wrap {
                    for y in top..=bot {
                        self.clear_row_wrap_and_spacer(y);
                    }
                }
                self.active_map[top..=bot].rotate_left(count);
                self.active_row_gen[top..=bot].rotate_left(count);
                for y in (bot + 1 - count)..=bot {
                    let rid = self.alloc_row_id();
                    let (pidx, phys) = self.active_map[y];
                    self.pages[pidx as usize].init_blank_phys_row(phys, rid, style);
                    let g = self.next_gen();
                    self.active_row_gen[y] = g;
                }
                self.style_cache.valid = false;
            } else {
                // Multi-page in-place sub-region scroll (`scroll_top > 0` or `CSI M`):
                // never touches scrollback; copies rows in place within `top..=bot`.
                let clear_wrap = is_delete_lines
                    || (clear_subregion_wrap && (self.scroll_top > 0 || self.scroll_bottom + 1 < self.rows));
                let top = self.scroll_top;
                let bot = self.scroll_bottom;
                if clear_wrap {
                    for y in top..=bot {
                        self.clear_row_wrap_and_spacer(y);
                    }
                }
                for y in top..=bot {
                    if y + count <= bot {
                        let src = self.active_map[y + count];
                        let dst = self.active_map[y];
                        self.copy_row_full(src, dst);
                        self.active_row_gen[y] = self.active_row_gen[y + count];
                    } else {
                        let rid = self.alloc_row_id();
                        let (pidx, phys) = self.active_map[y];
                        self.pages[pidx as usize].init_blank_phys_row(phys, rid, style);
                        let g = self.next_gen();
                        self.active_row_gen[y] = g;
                    }
                }
                self.style_cache.valid = false;
            }
        } else {
            // Margin-limited scroll: clear straddling wide chars preserving style & hyperlink.
            let (l, r) = (self.left_margin, self.right_margin);
            let top = self.scroll_top;
            let bot = self.scroll_bottom;
            for y in top..=bot {
                self.clear_margin_wide(y, l, r);
            }
            for y in top..=bot {
                if y + count <= bot {
                    let src = self.active_map[y + count];
                    let dst = self.active_map[y];
                    self.copy_row_span(src, dst, l, r);
                } else {
                    self.clear_row_span(y, l, r, style);
                }
                self.touch_row(y);
            }
        }
    }

    /// Scroll the scroll region down by `count`: blank rows appear at the top.
    /// Never touches scrollback.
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

        let top = self.scroll_top;
        let bot = self.scroll_bottom;

        if self.full_width_margins() {
            // Ghostty `Terminal.insertLines` / `scrollDown` clears wrap & trailing spacer on full-width.
            for y in top..=bot {
                self.clear_row_wrap_and_spacer(y);
            }
            if self.max_scrollback == 0 {
                self.active_map[top..=bot].rotate_right(count);
                self.active_row_gen[top..=bot].rotate_right(count);
                for y in top..top + count {
                    let rid = self.alloc_row_id();
                    let (pidx, phys) = self.active_map[y];
                    self.pages[pidx as usize].init_blank_phys_row(phys, rid, style);
                    let g = self.next_gen();
                    self.active_row_gen[y] = g;
                }
            } else {
                for y in (top..=bot).rev() {
                    if y >= top + count {
                        let src = self.active_map[y - count];
                        let dst = self.active_map[y];
                        self.copy_row_full(src, dst);
                        self.active_row_gen[y] = self.active_row_gen[y - count];
                    } else {
                        let rid = self.alloc_row_id();
                        let (pidx, phys) = self.active_map[y];
                        self.pages[pidx as usize].init_blank_phys_row(phys, rid, style);
                        let g = self.next_gen();
                        self.active_row_gen[y] = g;
                    }
                }
            }
            self.style_cache.valid = false;
        } else {
            let (l, r) = (self.left_margin, self.right_margin);
            for y in top..=bot {
                self.clear_margin_wide(y, l, r);
            }
            for y in (top..=bot).rev() {
                if y >= top + count {
                    let src = self.active_map[y - count];
                    let dst = self.active_map[y];
                    self.copy_row_span(src, dst, l, r);
                } else {
                    self.clear_row_span(y, l, r, style);
                }
                self.touch_row(y);
            }
        }
    }

    fn clear_row_wrap_and_spacer(&mut self, y: usize) {
        let cols = self.cols;
        let (pidx, phys) = self.active_map[y];
        let mut changed = false;
        {
            let page = &mut self.pages[pidx as usize];
            let meta = page.meta_mut(phys);
            if meta.flags.has(RowFlags::WRAPPED) {
                meta.flags.set(RowFlags::WRAPPED, false);
                changed = true;
            }
            if meta.flags.has(RowFlags::WRAP_CONTINUATION) {
                meta.flags.set(RowFlags::WRAP_CONTINUATION, false);
                changed = true;
            }
            if cols > 0 && page.row_cells(phys)[cols - 1].is_spacer_head() {
                page.row_cells_mut(phys)[cols - 1].clear_content_keep_style();
                changed = true;
            }
        }
        // `D5`: bump `row_gen` whenever `wrapped`, `wrap_continuation`, or spacer changed.
        if changed {
            self.touch_row(y);
        }
    }

    /// Clear wide characters straddling `left..=right` and orphaned `WideSpacerHead` at
    /// `cols - 1` before a margin-limited row shift, preserving style & hyperlink
    /// (matches Ghostty `Terminal.rowWillBeShifted`).
    fn clear_margin_wide(&mut self, y: usize, left: usize, right: usize) {
        let cols = self.cols;
        let (pidx, phys) = self.active_map[y];
        let page = &mut self.pages[pidx as usize];
        if !page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
            return;
        }
        let cells = page.row_cells_mut(phys);
        if (right + 1 == cols || left < 2) && cols > 0 && cells[cols - 1].is_spacer_head() {
            cells[cols - 1].clear_content_keep_style();
        }
        if left > 0 && cells[left].is_wide_tail() {
            cells[left - 1].clear_content_keep_style();
            cells[left].clear_content_keep_style();
        }
        if right + 1 < cols && cells[right].is_wide_head() {
            cells[right].clear_content_keep_style();
            cells[right + 1].clear_content_keep_style();
        }
    }

    fn clear_row_span(&mut self, y: usize, l: usize, r: usize, style: &Style) {
        let bg = style.blank_bg();
        let blank_sid = if bg.is_default() { 0 } else { self.intern_style_for_row(y, bg) };
        let blank = Cell::blank(blank_sid);
        let (pidx, phys) = self.active_map[y];
        let page = &mut self.pages[pidx as usize];
        let had_links = page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS);
        for x in l..=r {
            let prev_link = page.row_cells(phys)[x].has_hyperlink();
            page.row_cells_mut(phys)[x] = blank;
            if had_links && prev_link {
                page.set_hyperlink(phys, x as u16, 0);
            }
        }
        if blank_sid != 0 {
            let meta = page.meta_mut(phys);
            meta.flags.set(RowFlags::HAS_STYLES, true);
            meta.flags.set(RowFlags::BLANK, false);
        }
    }

    // ------------------------------------------------------------------
    // Resize (without reflow and with pin-tracked bulk reflow)
    // ------------------------------------------------------------------

    /// Resize without reflow matching Ghostty `PageList.resizeWithoutReflow` +
    /// `Screen.cursorReload` (used for alternate screen and `?7l` primary).
    pub fn resize_clamped(&mut self, cols: usize, rows: usize) {
        self.resize_clamped_with_anchors(cols, rows, &mut []);
    }

    /// Like [`Self::resize_clamped`], updating any tracked `anchor_row_id` whose row received a
    /// fresh `row_id` due to column truncation (`V4`).
    pub fn resize_clamped_with_anchors(&mut self, cols: usize, rows: usize, anchors: &mut [u64]) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let pull_on_grow = self.cursor.y >= self.rows - 1;

        if cols != self.cols {
            let old_cols = self.cols;
            let new_cap = choose_page_cap(cols, rows, self.max_scrollback);
            let mut new_pages: VecDeque<Page> = VecDeque::new();
            let mut new_active_map: Vec<(u32, u16)> = Vec::with_capacity(self.rows);
            let sb_len = self.scrollback_len();
            let old_zero_sb = self.max_scrollback == 0 && sb_len == 0;

            // Rebuild pages at `new_cols` sequentially in O(total_rows), arming
            // `HAS_STYLES | HAS_CLUSTERS` before interning each row (`D2c`) and minting
            // a fresh `row_id` if narrowing actually truncated non-default cells (`D5`).
            let mut cur_page = Page::new(cols, if self.max_scrollback == 0 { self.rows } else { new_cap });
            let mut src_iter_pidx = 0usize;
            let mut src_iter_off = 0usize;
            for lin_y in 0..self.total_rows {
                if !cur_page.has_tail_capacity() {
                    new_pages.push_back(cur_page);
                    cur_page = Page::new(cols, new_cap);
                }
                let (spidx, sphys) = if old_zero_sb {
                    let (p, r) = self.active_map[lin_y];
                    (p as usize, r)
                } else {
                    while src_iter_off >= self.pages[src_iter_pidx].len_rows() {
                        src_iter_pidx += 1;
                        src_iter_off = 0;
                    }
                    let phys = self.pages[src_iter_pidx].start_row + src_iter_off as u16;
                    src_iter_off += 1;
                    (src_iter_pidx, phys)
                };
                let sp = &self.pages[spidx];
                let mut sm = *sp.meta(sphys);
                let dst_phys = cur_page.start_row + cur_page.len_rows;
                cur_page.len_rows += 1;
                // Arm flags BEFORE interning cells so mid-row compaction scans `dst_phys` (`D2c`).
                cur_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_STYLES | RowFlags::HAS_CLUSTERS, true);

                let copy_cols = old_cols.min(cols);
                let src_cells = sp.row_cells(sphys);
                // If narrowing dropped non-default cells past `cols` (or split a wide head at
                // `cols - 1`), mint a fresh `row_id` so scrollback rows never mutate under the
                // same `row_id` (`D5`).
                let truncated_content = cols < old_cols
                    && (src_cells[cols..old_cols].iter().any(|c| !c.is_default())
                        || src_cells[cols - 1].is_wide_head());
                if truncated_content {
                    let old_id = sm.row_id;
                    sm.row_id = self.alloc_row_id();
                    for a in anchors.iter_mut() {
                        if *a == old_id {
                            *a = sm.row_id;
                        }
                    }
                }

                let mut any_style = false;
                let mut any_cluster = false;
                let mut any_wide = false;
                let mut any_link = false;
                let mut any_non_default = false;

                for (x, &src_c) in src_cells.iter().enumerate().take(copy_cols) {
                    let mut c = src_c;
                    if cols < old_cols && x == cols - 1 && c.is_wide_head() {
                        c = Cell::DEFAULT;
                    }
                    if cols > old_cols && x == old_cols - 1 && c.is_spacer_head() {
                        c.clear_content_keep_style();
                    }
                    if c.style_id != 0 {
                        c.style_id = cur_page.intern_style(sp.styles.get(c.style_id));
                        any_style = true;
                    }
                    if let Some(cid) = c.cluster_id() {
                        if let Some(txt) = sp.clusters.get(cid)
                            && let Some(ncid) = cur_page.insert_cluster_str(txt)
                        {
                            c.content = crate::term::page::CLUSTER_BASE + ncid;
                            any_cluster = true;
                        } else {
                            c.content = 0;
                        }
                    }
                    if c.has_hyperlink() {
                        let lid = sp.get_hyperlink(sphys, x as u16);
                        if lid != 0 {
                            cur_page.set_hyperlink(dst_phys, x as u16, lid);
                            any_link = true;
                        } else {
                            c.set_hyperlink(false);
                        }
                    }
                    if c.is_wide_head() || c.is_wide_tail() || c.is_spacer_head() {
                        any_wide = true;
                    }
                    if !c.is_default() {
                        any_non_default = true;
                    }
                    cur_page.row_cells_mut(dst_phys)[x] = c;
                }

                if cols > old_cols {
                    sm.flags.set(RowFlags::WRAPPED, false);
                }
                sm.flags.set(RowFlags::HAS_STYLES, any_style);
                sm.flags.set(RowFlags::HAS_CLUSTERS, any_cluster);
                sm.flags.set(RowFlags::HAS_HYPERLINKS, any_link);
                sm.flags.set(RowFlags::HAS_WIDE, any_wide);
                sm.flags.set(RowFlags::BLANK, !any_non_default);
                sm.flags.set(RowFlags::DIRTY, true);
                *cur_page.meta_mut(dst_phys) = sm;

                if lin_y >= sb_len {
                    new_active_map.push((new_pages.len() as u32, dst_phys));
                }
            }
            new_pages.push_back(cur_page);

            self.pages = new_pages;
            self.recycled_page = None;
            self.active_map = new_active_map;
            self.cols = cols;
            self.page_cap_rows = new_cap;
            self.style_cache.valid = false;

            if cols < old_cols {
                self.cursor.x = self.cursor.x.min(cols - 1);
                if let Some(saved) = &mut self.saved_cursor {
                    saved.x = saved.x.min(cols - 1);
                }
            }
        }

        let _ = self.resize_rows_inner(rows, pull_on_grow, false, false);
        self.prune_scrollback_to_cap(anchors);
        self.apply_pending_wrap_advance(cols);
        self.bump_all_active_gens();
        self.reset_margins();
        self.previous_char = None;
    }

    /// Resize with reflow matching Ghostty `PageList.resize`:
    /// - Same columns: row resize only.
    /// - Growing columns: reflow columns first (unwrapping), then resize rows.
    /// - Shrinking columns: resize rows first (preserving pins and, for `max_scrollback == 0`
    ///   `R1`, keeping evicted rows through reflow), then reflow columns and reload pins.
    pub fn resize_reflow(&mut self, cols: usize, rows: usize) {
        self.resize_reflow_with_anchors(cols, rows, &mut []);
    }

    /// Like [`Self::resize_reflow`], while updating each tracked scrollback/screen `row_id` in
    /// `anchors` to the new `row_id` that holds that row's leading column after reflow (`V4`).
    /// Evicted or unknown anchors are set to `0`.
    pub fn resize_reflow_with_anchors(&mut self, cols: usize, rows: usize, anchors: &mut [u64]) {
        use std::cmp::Ordering;
        let cols = cols.max(1);
        let rows = rows.max(1);
        let pull_on_grow = self.cursor.y >= self.rows - 1;

        match cols.cmp(&self.cols) {
            Ordering::Equal => {
                let _ = self.resize_rows_inner(rows, pull_on_grow, false, false);
                self.prune_scrollback_to_cap(anchors);
                self.apply_pending_wrap_advance(cols);
                self.bump_all_active_gens();
            }
            Ordering::Greater => {
                let sb = self.scrollback_len();
                let cur_pin = Some((sb + self.cursor.y, self.cursor.x));
                let saved_pin = self.saved_cursor.as_ref().map(|s| (sb + s.y, s.x));
                self.reflow_cols_only(cols, cur_pin, saved_pin, anchors);
                let _ = self.resize_rows_inner(rows, pull_on_grow, false, false);
                self.prune_scrollback_to_cap(anchors);
                self.apply_pending_wrap_advance(cols);
                self.bump_all_active_gens();
            }
            Ordering::Less => {
                // `R1`: even when `max_scrollback == 0`, keep top rows pushed off during
                // row shrink until after column reflow finishes (matching Ghostty's page-backed
                // reflow before `eraseHistory`).
                let (cur_pin, saved_pin) = self.resize_rows_inner(rows, pull_on_grow, true, true);
                self.reflow_cols_only(cols, cur_pin, saved_pin, anchors);
                self.prune_scrollback_to_cap(anchors);
                self.apply_pending_wrap_advance(cols);
                self.bump_all_active_gens();
            }
        }
        self.reset_margins();
        self.previous_char = None;
    }

    /// Ghostty `Screen.resize` (`Screen.zig:2367`): if resize left `pending_wrap` set on a
    /// cursor (or saved cursor) no longer at `cols - 1` (including off-top reset to `(0, 0)` —
    /// `R2`!), clear `pending_wrap` and advance `x += 1`.
    fn apply_pending_wrap_advance(&mut self, cols: usize) {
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
    }

    fn bump_all_active_gens(&mut self) {
        for y in 0..self.rows {
            let g = self.next_gen();
            self.active_row_gen[y] = g;
            let (pidx, phys) = self.active_map[y];
            self.pages[pidx as usize].meta_mut(phys).flags.set(RowFlags::DIRTY, true);
        }
    }

    /// Bulk-run, pin-tracked column reflow into a fresh `PageRing` at `new_cols`
    /// (matching Ghostty `PageList.resizeCols` + `ReflowCursor` + `Screen.cursorReload`).
    fn reflow_cols_only(&mut self, new_cols: usize, cursor_pin: ResizePin, saved_pin: ResizePin, anchors: &mut [u64]) {
        // Resolve tracked view-anchor row_ids to virtual screen row indices before replacing `pages`.
        let anchor_virts: Vec<Option<usize>> =
            anchors.iter().map(|&id| if id == 0 { None } else { self.find_row_id(id) }).collect();
        let mut mapped_anchors: Vec<Option<usize>> = vec![None; anchors.len()];

        let old_sb_len = self.scrollback_len();
        let cursor_in_active = cursor_pin.and_then(|(vy, _)| vy.checked_sub(old_sb_len));
        let (remaining_rows, wrapped_before) = if let Some(cy) = cursor_in_active {
            let cy = cy.min(self.rows.saturating_sub(1));
            let rem = self.rows.saturating_sub(cy + 1);
            let mut wrapped = 0usize;
            for y in 0..=cy {
                if self.viewport_row(y).wrap_continuation() {
                    wrapped += 1;
                }
            }
            (rem, wrapped)
        } else {
            (0, 0)
        };

        let old_cols = self.cols;
        let old_total = self.total_rows;
        let old_pages = std::mem::take(&mut self.pages);
        let old_active_map = std::mem::take(&mut self.active_map);
        let old_zero_sb = self.max_scrollback == 0 && old_sb_len == 0;
        self.recycled_page = None;
        self.style_cache.valid = false;

        let new_cap = if self.max_scrollback == 0 {
            default_page_rows(new_cols).max(self.rows)
        } else {
            choose_page_cap(new_cols, self.rows, self.max_scrollback)
        };

        // Destination reflow cursor over a fresh `VecDeque<Page>`.
        let mut dst_pages: VecDeque<Page> = VecDeque::new();
        let mut first_page = Page::new(new_cols, new_cap);
        let first_rid = self.alloc_row_id();
        let mut dst_phys = first_page.push_blank_row(first_rid, &Style::default());
        dst_pages.push_back(first_page);
        let mut dst_total_rows = 1usize;

        let mut dx = 0usize;
        let mut pending_wrap = false;
        let mut deferred_new_rows = 0usize;
        let mut mapped_cursor: Option<(usize, usize)> = None;
        let mut mapped_saved: Option<(usize, usize)> = None;

        // Per-source-page style remap cache (invalidated whenever src page, dst page, or
        // dst page's `styles.epoch` changes — `D2b`).
        let mut style_remap: Vec<u16> = Vec::new();
        let mut remap_src_pidx = usize::MAX;
        let mut remap_dst_pidx = usize::MAX;
        let mut remap_dst_epoch = u64::MAX;

        let push_dst_row = |dst_pages: &mut VecDeque<Page>,
                            dst_phys: &mut u16,
                            dst_total_rows: &mut usize,
                            next_row_id: &AtomicU64,
                            semantic: SemanticPrompt,
                            wrap_cont: bool| {
            let rid = next_row_id.fetch_add(1, Ordering::Relaxed);
            if dst_pages.back().unwrap().has_tail_capacity() {
                *dst_phys = dst_pages.back_mut().unwrap().push_blank_row(rid, &Style::default());
            } else {
                let mut np = Page::new(new_cols, new_cap);
                *dst_phys = np.push_blank_row(rid, &Style::default());
                dst_pages.push_back(np);
            }
            let m = dst_pages.back_mut().unwrap().meta_mut(*dst_phys);
            m.semantic = semantic;
            if wrap_cont {
                m.flags.set(RowFlags::WRAP_CONTINUATION, true);
            }
            *dst_total_rows += 1;
        };

        // Build exact linear iterator over source `(page_idx, phys_row)` pairs.
        // Fast path: when `old_zero_sb` is true (single-page ring), walk `old_active_map`;
        // otherwise walk `old_pages` in order `start_row..start_row+len_rows`.
        let mut virt_idx = 0usize;
        let mut src_iter_pidx = 0usize;
        let mut src_iter_off = 0usize;

        while virt_idx < old_total {
            let (spidx, sphys) = if old_zero_sb {
                let (p, r) = old_active_map[virt_idx];
                (p as usize, r)
            } else {
                while src_iter_off >= old_pages[src_iter_pidx].len_rows() {
                    src_iter_pidx += 1;
                    src_iter_off = 0;
                }
                let phys = old_pages[src_iter_pidx].start_row + src_iter_off as u16;
                src_iter_off += 1;
                (src_iter_pidx, phys)
            };

            let src_page = &old_pages[spidx];
            let src_meta = *src_page.meta(sphys);
            let src_wrap_continuation = src_meta.wrap_continuation();
            let src_wrapped = src_meta.wrapped();

            let cursor_x_on_row = cursor_pin.and_then(|(vy, x)| (vy == virt_idx).then_some(x));
            let mut saved_x_on_row = saved_pin.and_then(|(vy, x)| (vy == virt_idx).then_some(x));

            let mut cols_len = if src_wrapped { old_cols } else { src_page.trimmed_len(sphys).min(old_cols) };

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
            if cols_len == 0 && src_meta.semantic != SemanticPrompt::Output {
                cols_len = 1;
            }

            if cols_len == 0 {
                if !anchor_virts.is_empty() {
                    let row_slot = if !src_wrap_continuation {
                        dst_total_rows - 1 + deferred_new_rows
                    } else {
                        dst_total_rows - 1
                    };
                    for (ai, &av) in anchor_virts.iter().enumerate() {
                        if av == Some(virt_idx) {
                            mapped_anchors[ai] = Some(row_slot);
                        }
                    }
                }
                if !src_wrap_continuation {
                    deferred_new_rows += 1;
                }
                virt_idx += 1;
                continue;
            }

            while deferred_new_rows > 0 {
                push_dst_row(
                    &mut dst_pages,
                    &mut dst_phys,
                    &mut dst_total_rows,
                    &self.next_row_id,
                    SemanticPrompt::Output,
                    false,
                );
                dx = 0;
                pending_wrap = false;
                deferred_new_rows -= 1;
            }

            // Record destination row for any tracked anchor pinned to `virt_idx` (`V4`).
            if !anchor_virts.is_empty() {
                let target_dst = if pending_wrap { dst_total_rows } else { dst_total_rows - 1 };
                for (ai, &av) in anchor_virts.iter().enumerate() {
                    if av == Some(virt_idx) {
                        mapped_anchors[ai] = Some(target_dst);
                    }
                }
            }

            {
                let cur_meta = dst_pages.back_mut().unwrap().meta_mut(dst_phys);
                if !src_wrap_continuation || (!pending_wrap && (dx == 0 || cur_meta.semantic == SemanticPrompt::Output))
                {
                    cur_meta.semantic = src_meta.semantic;
                }
            }

            let src_cells = src_page.row_cells(sphys);
            let row_has_pins = cursor_x_on_row.is_some() || saved_x_on_row.is_some();
            let simple_row = !row_has_pins
                && !src_meta.flags.has(RowFlags::HAS_CLUSTERS)
                && !src_meta.flags.has(RowFlags::HAS_HYPERLINKS);
            let cont_semantic = match src_meta.semantic {
                SemanticPrompt::Prompt => SemanticPrompt::PromptContinuation,
                other => other,
            };

            let mut sx = 0usize;
            while sx < cols_len {
                if pending_wrap {
                    dst_pages.back_mut().unwrap().meta_mut(dst_phys).flags.set(RowFlags::WRAPPED, true);
                    push_dst_row(
                        &mut dst_pages,
                        &mut dst_phys,
                        &mut dst_total_rows,
                        &self.next_row_id,
                        cont_semantic,
                        true,
                    );
                    dx = 0;
                    pending_wrap = false;
                }

                // Bulk fast path for simple rows (no pins, no clusters, no hyperlinks):
                // copy maximal runs of narrow/complete-wide cells straight across 8B slices.
                if simple_row {
                    let cur_dst_pidx = dst_pages.len() - 1;
                    let cur_dst_epoch = dst_pages.back().unwrap().styles.epoch;
                    if src_meta.flags.has(RowFlags::HAS_STYLES)
                        && (remap_src_pidx != spidx
                            || remap_dst_pidx != cur_dst_pidx
                            || remap_dst_epoch != cur_dst_epoch)
                    {
                        style_remap.clear();
                        style_remap.resize(src_page.styles.len(), u16::MAX);
                        style_remap[0] = 0;
                        remap_src_pidx = spidx;
                        remap_dst_pidx = cur_dst_pidx;
                        remap_dst_epoch = cur_dst_epoch;
                    }

                    let avail = new_cols - dx;
                    let max_run = (cols_len - sx).min(avail);
                    // Find length of contiguous simple cells (stopping before WideSpacerHead,
                    // orphan WideTail, or a Wide head that cannot fit both cells in `max_run`).
                    let mut run = 0usize;
                    let mut run_has_wide = false;
                    let mut run_has_style = false;
                    while run < max_run {
                        let c = src_cells[sx + run];
                        match c.wide_tag() {
                            WideTag::Narrow => {
                                if c.style_id != 0 {
                                    run_has_style = true;
                                }
                                run += 1;
                            }
                            WideTag::Wide => {
                                if run + 2 <= max_run && sx + run + 1 < old_cols {
                                    if c.style_id != 0 {
                                        run_has_style = true;
                                    }
                                    run_has_wide = true;
                                    run += 2;
                                } else {
                                    break;
                                }
                            }
                            WideTag::WideTail | WideTag::WideSpacerHead => break,
                        }
                    }

                    if run > 0 {
                        let dst_page = dst_pages.back_mut().unwrap();
                        if !run_has_style {
                            dst_page.row_cells_mut(dst_phys)[dx..dx + run].copy_from_slice(&src_cells[sx..sx + run]);
                        } else {
                            // Arm `HAS_STYLES` BEFORE interning so any mid-run compaction scans
                            // cells already written to `dst_phys` (`D2b`).
                            dst_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_STYLES, true);
                            for i in 0..run {
                                let mut c = src_cells[sx + i];
                                let old_sid = c.style_id as usize;
                                if old_sid != 0 {
                                    let mapped = style_remap[old_sid];
                                    let new_sid = if mapped != u16::MAX {
                                        mapped
                                    } else {
                                        let ns = dst_page.intern_style(src_page.styles.get(c.style_id));
                                        if dst_page.styles.epoch != remap_dst_epoch {
                                            style_remap.fill(u16::MAX);
                                            style_remap[0] = 0;
                                            remap_dst_epoch = dst_page.styles.epoch;
                                        }
                                        style_remap[old_sid] = ns;
                                        ns
                                    };
                                    c.style_id = new_sid;
                                }
                                dst_page.row_cells_mut(dst_phys)[dx + i] = c;
                            }
                        }
                        let dm = dst_page.meta_mut(dst_phys);
                        dm.flags.set(RowFlags::BLANK, false);
                        if run_has_style {
                            dm.flags.set(RowFlags::HAS_STYLES, true);
                        }
                        if run_has_wide {
                            dm.flags.set(RowFlags::HAS_WIDE, true);
                        }
                        sx += run;
                        if dx + run >= new_cols {
                            dx = new_cols - 1;
                            pending_wrap = true;
                        } else {
                            dx += run;
                        }
                        continue;
                    }
                }

                // General per-cell path (pins, clusters, hyperlinks, or wide char at boundary).
                let c = src_cells[sx];
                if c.is_spacer_head() || c.is_wide_tail() {
                    if cursor_x_on_row == Some(sx) {
                        mapped_cursor = Some((dst_total_rows - 1, dx));
                    }
                    if saved_x_on_row == Some(sx) {
                        mapped_saved = Some((dst_total_rows - 1, dx));
                    }
                    sx += 1;
                    continue;
                }

                let is_wide = c.is_wide_head();
                if is_wide && new_cols == 1 {
                    if cursor_x_on_row.is_some_and(|x| x == sx || x == sx + 1) {
                        mapped_cursor = Some((dst_total_rows - 1, 0));
                    }
                    if saved_x_on_row.is_some_and(|x| x == sx || x == sx + 1) {
                        mapped_saved = Some((dst_total_rows - 1, 0));
                    }
                    let bg = src_page.styles.get(c.style_id).blank_bg();
                    let dst_page = dst_pages.back_mut().unwrap();
                    dst_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_STYLES, true);
                    let bsid = dst_page.intern_style(bg);
                    dst_page.row_cells_mut(dst_phys)[0] = Cell::blank(bsid);
                    let dm = dst_page.meta_mut(dst_phys);
                    if bsid != 0 {
                        dm.flags.set(RowFlags::BLANK, false);
                    }
                    dx = 0;
                    pending_wrap = true;
                    sx += 2;
                    continue;
                }

                if is_wide && dx + 2 > new_cols {
                    // Wide glyph doesn't fit on final column: write unstyled spacer head & wrap.
                    let dst_page = dst_pages.back_mut().unwrap();
                    if dx < new_cols {
                        dst_page.row_cells_mut(dst_phys)[dx] = Cell::spacer_head(0, false);
                        let dm = dst_page.meta_mut(dst_phys);
                        dm.flags.set(RowFlags::HAS_WIDE, true);
                        dm.flags.set(RowFlags::BLANK, false);
                    }
                    dst_page.meta_mut(dst_phys).flags.set(RowFlags::WRAPPED, true);
                    push_dst_row(
                        &mut dst_pages,
                        &mut dst_phys,
                        &mut dst_total_rows,
                        &self.next_row_id,
                        cont_semantic,
                        true,
                    );
                    dx = 0;
                    pending_wrap = false;
                    continue;
                }

                if cursor_x_on_row == Some(sx) {
                    mapped_cursor = Some((dst_total_rows - 1, dx));
                }
                if saved_x_on_row == Some(sx) {
                    mapped_saved = Some((dst_total_rows - 1, dx));
                }

                let dst_page = dst_pages.back_mut().unwrap();
                // Arm `HAS_STYLES` / `HAS_CLUSTERS` BEFORE interning so compaction sees cells
                // already written to `dst_phys` (`D2b`).
                if c.style_id != 0 {
                    dst_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_STYLES, true);
                }
                if c.is_cluster() {
                    dst_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_CLUSTERS, true);
                }
                let new_sid = if c.style_id == 0 { 0 } else { dst_page.intern_style(src_page.styles.get(c.style_id)) };
                let new_content = if let Some(cid) = c.cluster_id() {
                    if let Some(txt) = src_page.clusters.get(cid)
                        && let Some(ncid) = dst_page.insert_cluster_str(txt)
                    {
                        crate::term::page::CLUSTER_BASE + ncid
                    } else {
                        0
                    }
                } else {
                    c.content
                };
                let link_id = if c.has_hyperlink() { src_page.get_hyperlink(sphys, sx as u16) } else { 0 };
                let has_link = link_id != 0;

                let mut out_cell = Cell { content: new_content, style_id: new_sid, meta: c.meta };
                out_cell.set_hyperlink(has_link);
                dst_page.row_cells_mut(dst_phys)[dx] = out_cell;
                if has_link {
                    dst_page.set_hyperlink(dst_phys, dx as u16, link_id);
                }

                if is_wide {
                    dst_page.row_cells_mut(dst_phys)[dx + 1] = Cell::wide_tail(new_sid, has_link);
                    if has_link {
                        dst_page.set_hyperlink(dst_phys, (dx + 1) as u16, link_id);
                    }
                    if cursor_x_on_row == Some(sx + 1) {
                        mapped_cursor = Some((dst_total_rows - 1, dx + 1));
                    }
                    if saved_x_on_row == Some(sx + 1) {
                        mapped_saved = Some((dst_total_rows - 1, dx + 1));
                    }
                }

                let dm = dst_page.meta_mut(dst_phys);
                if !out_cell.is_default() {
                    dm.flags.set(RowFlags::BLANK, false);
                }
                if new_sid != 0 {
                    dm.flags.set(RowFlags::HAS_STYLES, true);
                }
                if new_content >= crate::term::page::CLUSTER_BASE {
                    dm.flags.set(RowFlags::HAS_CLUSTERS, true);
                }
                if is_wide {
                    dm.flags.set(RowFlags::HAS_WIDE, true);
                }

                if is_wide {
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
            virt_idx += 1;
        }

        // Pad to at least `self.rows` rows.
        while dst_total_rows < self.rows {
            push_dst_row(
                &mut dst_pages,
                &mut dst_phys,
                &mut dst_total_rows,
                &self.next_row_id,
                SemanticPrompt::Output,
                false,
            );
        }

        // Preserve empty active rows beneath the cursor like Ghostty `PageList.resizeCols`.
        let mut sb_len = dst_total_rows - self.rows;
        if let Some((cy, _)) = mapped_cursor
            && cy >= sb_len
        {
            let new_cy = cy - sb_len;
            // Count wrap_continuation in the active area `sb_len ..= sb_len + new_cy`.
            let mut wrapped_after = 0usize;
            let mut idx_in_dst = 0usize;
            for p in &dst_pages {
                let plen = p.len_rows();
                let p_end = idx_in_dst + plen;
                if p_end > sb_len && idx_in_dst <= cy {
                    let lo = sb_len.saturating_sub(idx_in_dst);
                    let hi = (cy - idx_in_dst).min(plen - 1);
                    for off in lo..=hi {
                        if p.meta(p.start_row + off as u16).wrap_continuation() {
                            wrapped_after += 1;
                        }
                    }
                }
                idx_in_dst = p_end;
            }
            let current_remaining = self.rows.saturating_sub(new_cy + 1);
            let mut req_rows = remaining_rows
                .saturating_sub(wrapped_after.saturating_sub(wrapped_before))
                .saturating_sub(current_remaining);
            while req_rows > 0 {
                push_dst_row(
                    &mut dst_pages,
                    &mut dst_phys,
                    &mut dst_total_rows,
                    &self.next_row_id,
                    SemanticPrompt::Output,
                    false,
                );
                sb_len += 1;
                req_rows -= 1;
            }
        }

        // Install the rebuilt pages, rebuild `active_map`, and enforce `max_scrollback`.
        self.cols = new_cols;
        self.page_cap_rows = choose_page_cap(new_cols, self.rows, self.max_scrollback);
        self.pages = dst_pages;
        self.total_rows = dst_total_rows;

        let pre_prune_total = self.total_rows;
        if self.max_scrollback == 0 {
            // Compact the tail `self.rows` into a single `cap_rows = self.rows` ring page so
            // `sb=0` stays strictly 1-page O(1) ring mode.
            let mut single = Page::new(new_cols, self.rows);
            let mut new_active_map = Vec::with_capacity(self.rows);
            for y in 0..self.rows {
                let (spidx, sphys) = self.locate_linear_row_in_pages(&self.pages, sb_len + y);
                let sp = &self.pages[spidx];
                let dphys = single.start_row + single.len_rows;
                single.len_rows += 1;
                copy_row_into_page(sp, sphys, &mut single, dphys);
                new_active_map.push((0, dphys));
            }
            self.pages.clear();
            self.pages.push_back(single);
            self.active_map = new_active_map;
            self.total_rows = self.rows;
        } else {
            self.rebuild_active_map();
            self.prune_scrollback_excess();
        }

        // Write updated `row_id`s back for tracked view anchors (`V4`), adjusting for any top
        // rows pruned by scrollback cap.
        if !anchors.is_empty() {
            let pruned = pre_prune_total.saturating_sub(self.total_rows);
            for (ai, slot) in anchors.iter_mut().enumerate() {
                if let Some(raw_y) = mapped_anchors[ai] {
                    if let Some(adj) = raw_y.checked_sub(pruned) {
                        let y = adj.min(self.total_rows.saturating_sub(1));
                        *slot = self.screen_row(y).row_id();
                    } else {
                        *slot = 0;
                    }
                } else {
                    *slot = 0;
                }
            }
        }

        // Reload `cursor` and `saved_cursor` pins (`Screen.cursorReload` + `R2`!).
        // Notice we intentionally preserve `pending_wrap` on off-top reset to `(0, 0)` so
        // `apply_pending_wrap_advance` advances `(0, 0) -> (1, 0)` matching Ghostty (`R2`).
        match mapped_cursor {
            Some((cy, cx)) if cy >= sb_len => {
                self.cursor.y = (cy - sb_len).min(self.rows - 1);
                self.cursor.x = cx.min(new_cols - 1);
            }
            _ => {
                self.cursor.x = 0;
                self.cursor.y = 0;
            }
        }
        if let Some(saved) = &mut self.saved_cursor {
            match mapped_saved {
                Some((scy, scx)) if scy >= sb_len => {
                    saved.y = (scy - sb_len).min(self.rows - 1);
                    saved.x = scx.min(new_cols - 1);
                }
                _ => {
                    saved.x = 0;
                    saved.y = 0;
                }
            }
        }
    }

    fn locate_linear_row_in_pages(&self, pages: &VecDeque<Page>, mut idx: usize) -> (usize, u16) {
        for (pidx, p) in pages.iter().enumerate() {
            let len = p.len_rows();
            if idx < len {
                return (pidx, p.start_row + idx as u16);
            }
            idx -= len;
        }
        panic!("locate_linear_row_in_pages out of bounds");
    }

    fn rebuild_active_map(&mut self) {
        let sb = self.scrollback_len();
        self.active_map.clear();
        self.active_map.reserve(self.rows);
        let mut seen = 0usize;
        for (pidx, page) in self.pages.iter().enumerate() {
            let len = page.len_rows();
            let end = seen + len;
            if end > sb {
                let lo = sb.saturating_sub(seen);
                for off in lo..len {
                    self.active_map.push((pidx as u32, page.start_row + off as u16));
                }
            }
            seen = end;
        }
        debug_assert_eq!(self.active_map.len(), self.rows);
    }

    /// Height-only resize matching Ghostty `PageList.resizeWithoutReflow`.
    ///
    /// When `keep_dropped_for_reflow` is true (`.lt` shrink before `reflow_cols_only`, `R1`),
    /// rows pushed off the top on a `max_scrollback == 0` screen are temporarily retained as
    /// scrollback inside `self.pages` so `reflow_cols_only` reflows them before trimming.
    fn resize_rows_inner(
        &mut self,
        new_rows: usize,
        pull: bool,
        defer_reload: bool,
        keep_dropped_for_reflow: bool,
    ) -> (ResizePin, ResizePin) {
        use std::cmp::Ordering;

        let mut cursor_y: isize = self.cursor.y as isize;
        let mut saved_y: Option<isize> = self.saved_cursor.as_ref().map(|s| s.y as isize);
        let sb0 = self.scrollback_len();
        let mut cursor_virt: Option<usize> = Some(sb0 + self.cursor.y);
        let mut saved_virt: Option<usize> = self.saved_cursor.as_ref().map(|s| sb0 + s.y);

        // If we are in `max_scrollback == 0` mode and changing row count (including when a
        // byte-budget widen just lowered `max_scrollback` to 0 from a multi-page screen),
        // unpack active rows into exact linear order first so growth/shrink matches PageRing.
        if self.max_scrollback == 0 && new_rows != self.rows {
            let cap = if keep_dropped_for_reflow { self.rows.max(new_rows) } else { new_rows };
            let mut lin = Page::new(self.cols, cap.max(self.rows));
            for y in 0..self.rows {
                let (pidx, phys) = self.active_map[y];
                let dphys = lin.start_row + lin.len_rows;
                lin.len_rows += 1;
                copy_row_into_page(&self.pages[pidx as usize], phys, &mut lin, dphys);
            }
            self.pages.clear();
            self.pages.push_back(lin);
            self.recycled_page = None;
            self.active_map.clear();
            for y in 0..self.rows {
                self.active_map.push((0, y as u16));
            }
            self.total_rows = self.rows;
            self.page_cap_rows = cap.max(self.rows).max(1);
            cursor_virt = Some(self.cursor.y);
            saved_virt = self.saved_cursor.as_ref().map(|s| s.y);
            self.style_cache.valid = false;
        }

        match new_rows.cmp(&self.rows) {
            Ordering::Equal => {}
            Ordering::Greater => {
                let add = new_rows - self.rows;
                if pull && self.max_scrollback > 0 {
                    let avail_sb = self.scrollback_len();
                    let from_sb = add.min(avail_sb);
                    let need_blank = add - from_sb;
                    cursor_y += from_sb as isize;
                    if let Some(sy) = &mut saved_y {
                        *sy += from_sb as isize;
                    }
                    for _ in 0..need_blank {
                        let _ = self.alloc_tail_row(&Style::default());
                        self.total_rows += 1;
                    }
                    self.rows = new_rows;
                    self.rebuild_active_map();
                    let mut new_gens = Vec::with_capacity(new_rows);
                    for _ in 0..from_sb {
                        new_gens.push(self.next_gen());
                    }
                    new_gens.extend_from_slice(&self.active_row_gen);
                    for _ in 0..need_blank {
                        new_gens.push(self.next_gen());
                    }
                    self.active_row_gen = new_gens;
                } else {
                    // Append `add` blank rows at bottom (cursor steady, no scrollback pull).
                    for _ in 0..add {
                        let slot = self.alloc_tail_row(&Style::default());
                        self.total_rows += 1;
                        self.active_map.push(slot);
                        let g = self.next_gen();
                        self.active_row_gen.push(g);
                    }
                    self.rows = new_rows;
                }
            }
            Ordering::Less => {
                let mut remove = self.rows - new_rows;
                let mut cur_rows = self.rows;
                while remove > 0 {
                    let tail_idx = cur_rows - 1;
                    let has_pin = cursor_y == tail_idx as isize || saved_y == Some(tail_idx as isize);
                    let (tpidx, tphys) = self.active_map[tail_idx];
                    let tail_has_text = self.pages[tpidx as usize].row_has_text(tphys);
                    if !has_pin && !tail_has_text {
                        // Trim trailing blank row from tail page.
                        self.active_map.pop();
                        self.active_row_gen.pop();
                        let back = self.pages.back_mut().unwrap();
                        back.len_rows -= 1;
                        if back.len_rows == 0 && self.pages.len() > 1 {
                            self.pages.pop_back();
                        }
                        self.total_rows -= 1;
                    } else {
                        // Push top active row into scrollback (or drop on `max_scrollback == 0`
                        // unless `keep_dropped_for_reflow` retains it for `.lt` reflow).
                        if self.max_scrollback > 0 {
                            if let Some(sink) = self.scrollback_sink.clone() {
                                sink(self.viewport_row(0));
                            }
                            self.active_map.remove(0);
                            self.active_row_gen.remove(0);
                            // `total_rows` stays unchanged while `cur_rows` shrinks by 1, so
                            // `scrollback_len = total_rows - cur_rows` grew by 1!
                            let limit = self.max_scrollback + (cur_rows - 1);
                            if self.total_rows > limit {
                                let before = self.total_rows;
                                // Temporarily update `self.rows` for prune_scrollback_excess? Easier: prune 1 directly.
                                self.prune_one_front_row();
                                if self.total_rows < before {
                                    cursor_virt = cursor_virt.and_then(|v| v.checked_sub(1));
                                    saved_virt = saved_virt.and_then(|v| v.checked_sub(1));
                                }
                            }
                        } else if keep_dropped_for_reflow {
                            // `R1`: leave row in `pages[0]` as temporary scrollback for reflow!
                            self.active_map.remove(0);
                            self.active_row_gen.remove(0);
                        } else {
                            // Alternate / non-reflow zero-scrollback screen drops top row permanently.
                            self.active_map.remove(0);
                            self.active_row_gen.remove(0);
                            self.prune_one_front_row();
                            cursor_virt = cursor_virt.and_then(|v| v.checked_sub(1));
                            saved_virt = saved_virt.and_then(|v| v.checked_sub(1));
                        }
                        cursor_y -= 1;
                        if let Some(sy) = &mut saved_y {
                            *sy -= 1;
                        }
                    }
                    cur_rows -= 1;
                    remove -= 1;
                }
                self.rows = new_rows;

                // Keep `max_scrollback == 0` compact (1 page of `new_rows`) when not deferring reflow.
                if self.max_scrollback == 0 && !keep_dropped_for_reflow {
                    let mut single = Page::new(self.cols, self.rows);
                    let mut new_active = Vec::with_capacity(self.rows);
                    for y in 0..self.rows {
                        let (spidx, sphys) = self.active_map[y];
                        let dphys = single.start_row + single.len_rows;
                        single.len_rows += 1;
                        copy_row_into_page(&self.pages[spidx as usize], sphys, &mut single, dphys);
                        new_active.push((0, dphys));
                    }
                    self.pages.clear();
                    self.pages.push_back(single);
                    self.active_map = new_active;
                    self.total_rows = self.rows;
                }
            }
        }

        self.style_cache.valid = false;
        if !defer_reload {
            // `R2`: keep `pending_wrap` intact on off-top reset so `apply_pending_wrap_advance`
            // advances `(0, 0) -> (1, 0)` when `pending_wrap` was set (matching Ghostty).
            if cursor_y < 0 {
                self.cursor.x = 0;
                self.cursor.y = 0;
            } else {
                self.cursor.y = (cursor_y as usize).min(new_rows - 1);
            }
            if let Some(saved) = &mut self.saved_cursor {
                if saved_y.unwrap_or(-1) < 0 {
                    saved.x = 0;
                    saved.y = 0;
                } else {
                    saved.y = (saved_y.unwrap() as usize).min(new_rows - 1);
                }
            }
        } else {
            self.cursor.y = cursor_y.max(0).min((new_rows - 1) as isize) as usize;
            if let Some(saved) = &mut self.saved_cursor {
                saved.y = saved_y.unwrap_or(0).max(0).min((new_rows - 1) as isize) as usize;
            }
        }

        self.reset_margins();
        self.previous_char = None;
        (cursor_virt.map(|vy| (vy, self.cursor.x)), saved_virt.zip(self.saved_cursor.as_ref().map(|s| s.x)))
    }

    /// Enforce `scrollback_len() <= max_scrollback` (and the single-page invariant when
    /// `max_scrollback == 0`), pruning oldest scrollback rows and clearing any tracked
    /// `anchors` whose row was evicted (`C1`).
    fn prune_scrollback_to_cap(&mut self, anchors: &mut [u64]) {
        if self.max_scrollback == 0 {
            if self.total_rows > self.rows || self.pages.len() != 1 {
                let mut single = Page::new(self.cols, self.rows);
                let mut new_active = Vec::with_capacity(self.rows);
                for y in 0..self.rows {
                    let (spidx, sphys) = self.active_map[y];
                    let dphys = single.start_row + single.len_rows;
                    single.len_rows += 1;
                    copy_row_into_page(&self.pages[spidx as usize], sphys, &mut single, dphys);
                    new_active.push((0, dphys));
                }
                self.pages.clear();
                self.pages.push_back(single);
                self.recycled_page = None;
                self.active_map = new_active;
                self.total_rows = self.rows;
                self.page_cap_rows = self.rows.max(1);
                self.style_cache.valid = false;
            }
        } else {
            while self.scrollback_len() > self.max_scrollback {
                if !anchors.is_empty() && !self.pages.is_empty() && self.pages[0].len_rows > 0 {
                    let evicted_id = self.pages[0].meta(self.pages[0].start_row).row_id;
                    for a in anchors.iter_mut() {
                        if *a == evicted_id {
                            *a = 0;
                        }
                    }
                }
                self.prune_one_front_row();
            }
        }
        if !anchors.is_empty() {
            for a in anchors.iter_mut() {
                if *a != 0 && self.find_row_id(*a).is_none() {
                    *a = 0;
                }
            }
        }
    }

    fn prune_one_front_row(&mut self) {
        if self.pages.is_empty() || self.total_rows == 0 {
            return;
        }
        self.pages[0].start_row += 1;
        self.pages[0].len_rows -= 1;
        self.total_rows -= 1;
        if self.max_scrollback > 0 {
            self.evicted += 1;
        }
        if self.pages[0].len_rows == 0 && self.pages.len() > 1 {
            let mut p = self.pages.pop_front().unwrap();
            if self.recycled_page.is_none() && p.cols() == self.cols && p.cap_rows() == self.page_cap_rows {
                p.reset_in_place();
                self.recycled_page = Some(p);
            }
            for (pidx, _) in &mut self.active_map {
                *pidx -= 1;
            }
            self.style_cache.valid = false;
        }
    }

    /// Index of the last active row containing any non-default cell.
    pub fn last_used_row(&self) -> usize {
        for y in (0..self.rows).rev() {
            if !self.viewport_row(y).is_blank() {
                return y;
            }
        }
        0
    }

    /// Integrity verifier for `S4` invariants across every active & history row.
    pub fn assert_invariants(&self) {
        assert_eq!(self.active_map.len(), self.rows);
        assert_eq!(self.active_row_gen.len(), self.rows);
        let sum: usize = self.pages.iter().map(Page::len_rows).sum();
        assert_eq!(sum, self.total_rows);
        assert!(self.total_rows >= self.rows);
        for screen_y in 0..self.total_rows {
            let rv = self.screen_row(screen_y);
            let cells = rv.cells();
            assert_eq!(cells.len(), self.cols);
            for x in 0..self.cols {
                let c = cells[x];
                if let Some(ch) = c.scalar() {
                    assert!(!crate::term::page::is_control_scalar(ch), "control char {ch:?} at ({x},{screen_y})");
                }
                if c.is_wide_head() {
                    assert!(x + 1 < self.cols, "wide head at last col ({x},{screen_y})");
                    let tail = cells[x + 1];
                    assert!(tail.is_wide_tail(), "wide head without tail at ({x},{screen_y})");
                    assert_eq!(tail.style_id, c.style_id, "tail style_id mismatch at ({x},{screen_y})");
                    assert_eq!(tail.has_hyperlink(), c.has_hyperlink(), "tail link mismatch at ({x},{screen_y})");
                }
                if c.is_wide_tail() {
                    assert!(x > 0 && cells[x - 1].is_wide_head(), "orphan wide tail at ({x},{screen_y})");
                }
            }
        }
    }
}

/// Copy one row from `src_page[src_phys]` into `dst_page[dst_phys]` (translating styles,
/// clusters, links, and preserving `row_id` and `RowFlags`).
///
/// Arms `HAS_STYLES | HAS_CLUSTERS` on `dst_phys` BEFORE interning cells (`D2c`) so any
/// mid-row compaction marks already-copied cells `0..x` as live.
fn copy_row_into_page(src_page: &Page, src_phys: u16, dst_page: &mut Page, dst_phys: u16) {
    let sm = *src_page.meta(src_phys);
    let src_cells = src_page.row_cells(src_phys);
    let cols = src_cells.len().min(dst_page.cols());
    dst_page.meta_mut(dst_phys).flags.set(RowFlags::HAS_STYLES | RowFlags::HAS_CLUSTERS, true);
    for (x, &src_c) in src_cells.iter().enumerate().take(cols) {
        let mut c = src_c;
        if c.style_id != 0 {
            c.style_id = dst_page.intern_style(src_page.styles.get(c.style_id));
        }
        if let Some(cid) = c.cluster_id() {
            if let Some(txt) = src_page.clusters.get(cid)
                && let Some(ncid) = dst_page.insert_cluster_str(txt)
            {
                c.content = crate::term::page::CLUSTER_BASE + ncid;
            } else {
                c.content = 0;
            }
        }
        if c.has_hyperlink() {
            let lid = src_page.get_hyperlink(src_phys, x as u16);
            if lid != 0 {
                dst_page.set_hyperlink(dst_phys, x as u16, lid);
            } else {
                c.set_hyperlink(false);
            }
        }
        dst_page.row_cells_mut(dst_phys)[x] = c;
    }
    *dst_page.meta_mut(dst_phys) = sm;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(screen: &mut Screen, y: usize, s: &str) {
        let (pidx, phys) = screen.active_map[y];
        let page = &mut screen.pages[pidx as usize];
        for (i, ch) in s.chars().enumerate() {
            page.row_cells_mut(phys)[i] = Cell::from_char(ch, 0, WideTag::Narrow, false);
        }
        page.meta_mut(phys).flags.set(RowFlags::BLANK, false);
        screen.touch_row(y);
    }

    #[test]
    fn scrollback_sink_sees_rows_leaving_the_grid() {
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut s = Screen::new(3, 2, 10);
        let sink_seen = seen.clone();
        s.scrollback_sink = Some(Arc::new(move |row: RowView<'_>| sink_seen.lock().unwrap().push(row.text())));
        let style = Style::default();
        put(&mut s, 0, "a");
        put(&mut s, 1, "b");
        s.scroll_up(1, &style);
        assert_eq!(*seen.lock().unwrap(), vec!["a".to_string()]);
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
        assert_eq!(s.scrollback_len(), 1);
        assert_eq!(s.scrollback_row(0).text(), "aaa");
        assert_eq!(s.viewport_row(0).text(), "bbb");
        assert_eq!(s.viewport_row(2).text(), "");
        s.assert_invariants();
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
        assert_eq!(s.scrollback_len(), 0);
        assert_eq!(s.viewport_row(0).text(), "top");
        assert_eq!(s.viewport_row(1).text(), "bbb");
        assert_eq!(s.viewport_row(2).text(), "");
        assert_eq!(s.viewport_row(3).text(), "bot");
    }

    #[test]
    fn reflow_wider_unwraps() {
        let mut s = Screen::new(5, 3, 100);
        put(&mut s, 0, "abcde");
        {
            let (p, r) = s.active_page_row_mut(0);
            p.meta_mut(r).flags.set(RowFlags::WRAPPED, true);
        }
        put(&mut s, 1, "fgh");
        {
            let (p, r) = s.active_page_row_mut(1);
            p.meta_mut(r).flags.set(RowFlags::WRAP_CONTINUATION, true);
        }
        s.cursor.x = 3;
        s.cursor.y = 1;
        s.resize_reflow(10, 3);
        assert_eq!(s.viewport_row(0).text(), "abcdefgh");
        assert!(!s.viewport_row(0).wrapped());
        assert_eq!((s.cursor.x, s.cursor.y), (8, 0));
    }

    #[test]
    fn reflow_narrower_rewraps() {
        let mut s = Screen::new(10, 3, 100);
        put(&mut s, 0, "abcdefgh");
        s.cursor.x = 8;
        s.cursor.y = 0;
        s.resize_reflow(5, 3);
        assert_eq!(s.viewport_row(0).text(), "abcde");
        assert!(s.viewport_row(0).wrapped());
        assert_eq!(s.viewport_row(1).text(), "fgh");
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
        s.resize_reflow(10, 3);
        assert_eq!(s.scrollback_len(), 0);
        assert_eq!(s.viewport_row(0).text(), "aaa");
        assert_eq!(s.viewport_row(1).text(), "bbb");
        assert_eq!(s.viewport_row(2).text(), "ccc");
        assert_eq!(s.cursor.y, 2);
    }

    #[test]
    fn rows_shrink_drops_blank_bottom_first() {
        let mut s = Screen::new(10, 4, 100);
        put(&mut s, 0, "aaa");
        put(&mut s, 1, "bbb");
        s.cursor.y = 1;
        s.resize_reflow(10, 2);
        assert_eq!(s.scrollback_len(), 0);
        assert_eq!(s.viewport_row(0).text(), "aaa");
        assert_eq!(s.viewport_row(1).text(), "bbb");
        assert_eq!(s.cursor.y, 1);
    }

    #[test]
    fn rows_grow_preserves_cursor_when_not_at_bottom() {
        let mut s = Screen::new(10, 3, 100);
        put(&mut s, 0, "old");
        s.scroll_up(1, &Style::default());
        put(&mut s, 0, "cur");
        s.cursor.y = 0;
        s.resize_reflow(10, 5);
        assert_eq!(s.scrollback_len(), 1);
        assert_eq!(s.cursor.y, 0);
        assert_eq!(s.viewport_row(0).text(), "cur");
    }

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

    #[test]
    fn resize_clamped_keeps_bottom_rows_on_primary_and_alt() {
        let mut primary = Screen::new(10, 6, 100);
        for i in 0..6 {
            put(&mut primary, i, &format!("l{}", i + 1));
        }
        primary.cursor.y = 5;
        primary.resize_clamped(10, 3);
        assert_eq!(primary.scrollback_len(), 3);
        assert_eq!(primary.viewport_row(0).text(), "l4");
        assert_eq!(primary.viewport_row(1).text(), "l5");
        assert_eq!(primary.viewport_row(2).text(), "l6");

        let mut alt = Screen::new(10, 6, 0);
        for i in 0..6 {
            put(&mut alt, i, &format!("l{}", i + 1));
        }
        alt.cursor.y = 5;
        alt.resize_clamped(10, 3);
        assert_eq!(alt.scrollback_len(), 0);
        assert_eq!(alt.viewport_row(0).text(), "l4");
        assert_eq!(alt.viewport_row(2).text(), "l6");
    }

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

    /// Unit contract (`R2`): when cursor scrolls off the top while `pending_wrap` is set,
    /// `cursorReload` resets to `(0, 0)` and then advances to `(1, 0)` matching Ghostty.
    #[test]
    fn shrink_off_top_with_pending_wrap_advances_to_col_one() {
        let mut s = Screen::new(10, 6, 100);
        for i in 0..6 {
            put(&mut s, i, "0123456789");
        }
        s.cursor.x = 9;
        s.cursor.y = 1;
        s.cursor.pending_wrap = true;
        s.resize_reflow(10, 3);
        assert_eq!((s.cursor.x, s.cursor.y), (1, 0));
        assert!(!s.cursor.pending_wrap);
    }

    #[test]
    fn reflow_tracks_saved_cursor_across_width_change() {
        let mut s = Screen::new(5, 4, 100);
        put(&mut s, 0, "abcde");
        {
            let (p, r) = s.active_page_row_mut(0);
            p.meta_mut(r).flags.set(RowFlags::WRAPPED, true);
        }
        put(&mut s, 1, "fgh");
        {
            let (p, r) = s.active_page_row_mut(1);
            p.meta_mut(r).flags.set(RowFlags::WRAP_CONTINUATION, true);
        }
        s.saved_cursor = Some(SavedCursor { x: 2, y: 1, ..Default::default() });
        s.cursor.x = 3;
        s.cursor.y = 1;
        s.resize_reflow(10, 4);
        let saved = s.saved_cursor.as_ref().unwrap();
        assert_eq!((saved.x, saved.y), (7, 0));
    }

    /// Unit contract (`S3`): in-place page/row recycle ALWAYS assigns a fresh monotonic
    /// `row_id` and bumps `active_row_gen`, while unchanged scrolled rows keep their `row_id`
    /// and `row_gen` intact.
    #[test]
    fn row_id_and_row_gen_preserve_scrolled_lineage_and_mint_fresh_ids_on_recycle() {
        for &sb in &[0usize, 32usize] {
            let mut s = Screen::new(8, 3, sb);
            put(&mut s, 0, "r0");
            put(&mut s, 1, "r1");
            put(&mut s, 2, "r2");
            let id1 = s.row_id(1);
            let gen1 = s.row_gen(1);
            let id2 = s.row_id(2);
            let gen2 = s.row_gen(2);
            let mut seen_ids = std::collections::HashSet::new();
            seen_ids.insert(s.row_id(0));
            seen_ids.insert(id1);
            seen_ids.insert(id2);

            s.scroll_up(1, &Style::default());
            // Rows 1 and 2 moved up to 0 and 1 keeping exact row_id and row_gen.
            assert_eq!((s.row_id(0), s.row_gen(0)), (id1, gen1));
            assert_eq!((s.row_id(1), s.row_gen(1)), (id2, gen2));
            // Recycled row 2 MUST have a brand-new row_id and newer gen.
            assert!(seen_ids.insert(s.row_id(2)));
            assert!(s.row_gen(2) > gen2);

            // Scroll far past page capacity to force multiple page recycles: every minted id unique!
            for _ in 0..200 {
                s.scroll_up(1, &Style::default());
                assert!(seen_ids.insert(s.row_id(2)), "recycled row reused an old row_id (sb={sb})");
            }
            s.assert_invariants();
        }
    }

    /// Unit contract (`S6`): `screen_row(0..total_rows)` seamlessly spans scrollback + active
    /// with the exact same `RowView` API.
    #[test]
    fn screen_row_spans_scrollback_and_viewport_uniformly() {
        let mut s = Screen::new(8, 2, 10);
        put(&mut s, 0, "h0");
        put(&mut s, 1, "h1");
        s.scroll_up(1, &Style::default());
        put(&mut s, 1, "v1");
        assert_eq!(s.total_rows(), 3);
        assert_eq!(s.scrollback_len(), 1);
        assert_eq!(s.screen_row(0).text(), "h0");
        assert_eq!(s.screen_row(0).row_gen(), 0);
        assert_eq!(s.screen_row(1).text(), "h1");
        assert_eq!(s.screen_row(1).row_id(), s.viewport_row(0).row_id());
        assert_eq!(s.screen_row(2).text(), "v1");
        assert_eq!(s.screen_row(2).row_id(), s.viewport_row(1).row_id());
    }
}
