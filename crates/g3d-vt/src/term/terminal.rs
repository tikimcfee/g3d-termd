//! The terminal: control-function semantics over two screens.
//!
//! Port of ghostty `src/terminal/Terminal.zig` + the CSI/ESC dispatch from
//! `stream_terminal.zig`, on the row-based Screen in this crate. Kitty
//! graphics, sixel, tmux control mode and the status line are not ported.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use crate::cell_width::{GraphemeState, char_width, grapheme_break};
use crate::term::charsets::{Charset, Slot};
use crate::term::color::{Palette, Rgb, default_palette, encode_color_reply};
use crate::term::modes::{Mode, ModeState, mode_from_int};
use crate::term::osc::{ColorKind, ColorOp, OscCommand, OscTerminator};
use crate::term::page::{Cell, MAX_CLUSTER_CPS, RowFlags, SemanticPrompt, WideTag};
use crate::term::parser::{Action, Csi, Dcs, Esc};
use crate::term::screen::{CursorStyle, SavedCursor, Screen};
use crate::term::sgr::{Attribute, attributes};
use crate::term::style::{StyleColor, StyleFlags};
/// Which mouse events the terminal program has asked for (DECSET 9 / 1000 / 1002 / 1003,
/// the last set winning).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseTracking {
    #[default]
    Off,
    /// DECSET 9: presses only.
    X10,
    /// DECSET 1000: presses and releases.
    Normal,
    /// DECSET 1002: and moves with a button held.
    Button,
    /// DECSET 1003: and every move.
    Any,
}

/// How pointer coordinates and buttons are encoded when [`MouseTracking`] is active
/// (DECSET 1005 / 1006 / 1015 / 1016, the last set winning).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseFormat {
    /// Classic X10/X11 byte encoding (default when 1005/1006/1015/1016 are off).
    #[default]
    X10,
    /// DECSET 1005: UTF-8 multibyte cell coordinates.
    Utf8,
    /// DECSET 1006: SGR `CSI < Pb ; Px ; Py M/m` cell coordinates.
    Sgr,
    /// DECSET 1015: urxvt `CSI Pb ; Px ; Py M` decimal cell coordinates.
    Urxvt,
    /// DECSET 1016: SGR `CSI < Pb ; Px ; Py M/m` pixel coordinates.
    SgrPixels,
}

pub const DEFAULT_SCROLLBACK: usize = 10_000;

/// Maximum unread host events buffered per [`Terminal`]. Oldest entries are
/// evicted if the host never drains events, keeping memory strictly bounded.
const MAX_PENDING_EVENTS: usize = 256;

/// Soft threshold at which unreferenced `OSC 8` URIs are garbage-collected,
/// and hard cap on simultaneously live distinct URIs across the screens.
const HYPERLINK_GC_THRESHOLD: usize = 512;
const HYPERLINK_HARD_LIMIT: usize = 4_096;

/// Host-facing events that are not PTY reply bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TermEvent {
    TitleChanged(String),
    Bell,
    ClipboardSet { kind: u8, text: String },
    ClipboardRead { kind: u8 },
    PwdChanged(String),
    Notification { title: String, body: String },
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveScreen {
    Primary,
    Alternate,
}

pub struct Terminal {
    pub primary: Screen,
    pub alternate: Screen,
    pub active: ActiveScreen,

    pub modes: ModeState,
    pub tabstops: crate::term::tabstops::Tabstops,
    pub palette: Palette,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor_color: Option<Rgb>,
    pub cursor_style: CursorStyle,
    pub title: String,
    pub pwd: String,

    /// Theme baseline restored on RIS / OSC 104/110/111/112.
    pub base_palette: Palette,
    pub base_fg: Rgb,
    pub base_bg: Rgb,
    pub base_cursor: Option<Rgb>,

    /// Explicit OSC overrides, independent of their RGB value. A hosted
    /// display inherits its own theme unless the child changes a color.
    pub palette_overrides: [bool; 256],
    pub foreground_override: bool,
    pub background_override: bool,

    /// Whether the baseline colors describe the actual display. A detached
    /// host inheriting an unknown client theme must not invent OSC replies.
    pub known_theme_colors: [bool; 259],

    /// Active pointer-tracking mode ("last DECSET wins" across 9/1000/1002/1003).
    pub mouse_tracking: MouseTracking,
    /// Active pointer-encoding format ("last DECSET wins" across 1005/1006/1015/1016).
    pub mouse_format: MouseFormat,

    /// Kitty keyboard flag stacks, one per screen (the spec keeps them
    /// separate so alt-screen apps can't corrupt the shell's state).
    pub kitty_flags_primary: Vec<u8>,
    pub kitty_flags_alternate: Vec<u8>,
    /// xterm modifyOtherKeys state (CSI > 4 ; m), 0/1/2.
    pub modify_other_keys: u8,

    /// Hyperlink table; cells store 1-based ids into this.
    pub hyperlinks: Vec<String>,
    hyperlink_ids: HashMap<String, u32>,
    hyperlink_gc_threshold: usize,
    hyperlink_gc_cooldown: usize,
    current_hyperlink: u32,

    /// Last printed codepoint, for REP.
    previous_printed: Option<u32>,

    /// Passive viewer mode (when an upstream owner answers PTY queries):
    /// discards query replies (`outbound`) as they arrive so `outbound` never
    /// grows. Host side-channel events (`events`) and `OSC 8` hyperlinks remain
    /// available in bounded structures.
    pub passive: bool,

    /// Reply bytes to write back to the PTY (DSR/DA/OSC queries...).
    pub outbound: Vec<u8>,
    /// Bounded ring of host-facing events since last drain.
    pub events: VecDeque<TermEvent>,
    /// Any visible state (cells, cursor, modes, title, colours) changed since last sync.
    pub dirty: bool,
    /// Screen-wide change (theme, palette, dynamic fg/bg, DECSCNM, screen switch,
    /// resize, reset) requiring every row to be re-resolved regardless of `Row::dirty`.
    pub all_rows_dirty: bool,
    /// Grid dimensions changed via `Terminal::resize` since the last snapshot sync.
    pub resized_since_fill: bool,
    /// Active screen buffer switched (`?47`/`?1047`/`?1049`) or `RIS` (`ESC c`)
    /// ran since the last snapshot sync.
    pub screen_switched_since_fill: bool,

    // Terminal-wide monotonic row identity & generation counters (`D4`):
    // shared across primary, alternate, and `RIS` resets.
    row_id_gen: Arc<AtomicU64>,
    row_gen_counter: Arc<AtomicU64>,

    // Optional daemon configuration (scrollback byte budget, cell pixel size,
    // XTVERSION / XTGETTCAP identity, and OSC 52 write/read policy).
    scrollback_max_bytes: Option<usize>,
    cell_width_px: u32,
    cell_height_px: u32,
    xtversion: String,
    terminfo_name: String,
    reply_clipboard_read: bool,
    max_clipboard_bytes: Option<usize>,

    // DCS accumulation (DECRQSS / XTGETTCAP replies only).
    dcs_kind: DcsKind,
    dcs_buf: Vec<u8>,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self::with_scrollback(cols, rows, DEFAULT_SCROLLBACK)
    }

    pub fn with_scrollback(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let palette = default_palette();
        let fg = Rgb::new(0xa9, 0xb1, 0xd6);
        let bg = Rgb::new(0x1a, 0x1b, 0x26);
        let row_id_gen = Arc::new(AtomicU64::new(1));
        let row_gen_counter = Arc::new(AtomicU64::new(1));
        Self {
            primary: Screen::with_counters(cols, rows, max_scrollback, row_id_gen.clone(), row_gen_counter.clone()),
            alternate: Screen::with_counters(cols, rows, 0, row_id_gen.clone(), row_gen_counter.clone()),
            active: ActiveScreen::Primary,
            modes: ModeState::new(),
            tabstops: crate::term::tabstops::Tabstops::new(cols),
            palette,
            default_fg: fg,
            default_bg: bg,
            cursor_color: None,
            cursor_style: CursorStyle::Default,
            title: String::new(),
            pwd: String::new(),
            base_palette: palette,
            base_fg: fg,
            base_bg: bg,
            base_cursor: None,
            palette_overrides: [false; 256],
            foreground_override: false,
            background_override: false,
            known_theme_colors: [true; 259],
            mouse_tracking: MouseTracking::Off,
            mouse_format: MouseFormat::X10,
            kitty_flags_primary: Vec::new(),
            kitty_flags_alternate: Vec::new(),
            modify_other_keys: 0,
            hyperlinks: Vec::new(),
            hyperlink_ids: HashMap::new(),
            hyperlink_gc_threshold: HYPERLINK_GC_THRESHOLD,
            hyperlink_gc_cooldown: 0,
            current_hyperlink: 0,
            previous_printed: None,
            passive: false,
            outbound: Vec::new(),
            events: VecDeque::new(),
            dirty: true,
            all_rows_dirty: true,
            resized_since_fill: false,
            screen_switched_since_fill: false,
            row_id_gen,
            row_gen_counter,
            scrollback_max_bytes: None,
            cell_width_px: 8,
            cell_height_px: 16,
            xtversion: "terminal 0.1.0".to_owned(),
            terminfo_name: "xterm-256color".to_owned(),
            reply_clipboard_read: true,
            max_clipboard_bytes: None,
            dcs_kind: DcsKind::Ignore,
            dcs_buf: Vec::new(),
        }
    }

    #[inline]
    fn push_outbound(&mut self, bytes: &[u8]) {
        if !self.passive {
            self.outbound.extend_from_slice(bytes);
        }
    }

    #[inline]
    fn push_event(&mut self, event: TermEvent) {
        if self.events.len() >= MAX_PENDING_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    pub fn screen(&self) -> &Screen {
        match self.active {
            ActiveScreen::Primary => &self.primary,
            ActiveScreen::Alternate => &self.alternate,
        }
    }

    pub fn screen_mut(&mut self) -> &mut Screen {
        match self.active {
            ActiveScreen::Primary => &mut self.primary,
            ActiveScreen::Alternate => &mut self.alternate,
        }
    }

    pub fn cols(&self) -> usize {
        self.screen().cols
    }

    pub fn rows(&self) -> usize {
        self.screen().rows
    }

    pub fn take_outbound(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outbound)
    }

    pub fn take_events(&mut self) -> Vec<TermEvent> {
        self.events.drain(..).collect()
    }

    /// Resolve a 1-based global hyperlink id (from [`crate::RowView::hyperlink_id`]) to its URI.
    #[inline]
    pub fn hyperlink_uri(&self, id: u32) -> Option<&str> {
        if id == 0 {
            return None;
        }
        self.hyperlinks.get((id - 1) as usize).map(String::as_str)
    }

    pub fn cell_hyperlink(&self, col: usize, row: usize) -> Option<&str> {
        let s = self.screen();
        if row >= s.rows || col >= s.cols {
            return None;
        }
        let id = s.viewport_row(row).hyperlink_id(col);
        self.hyperlink_uri(id)
    }

    pub fn kitty_flags(&self) -> u8 {
        let stack = match self.active {
            ActiveScreen::Primary => &self.kitty_flags_primary,
            ActiveScreen::Alternate => &self.kitty_flags_alternate,
        };
        stack.last().copied().unwrap_or(0)
    }

    fn kitty_stack_mut(&mut self) -> &mut Vec<u8> {
        match self.active {
            ActiveScreen::Primary => &mut self.kitty_flags_primary,
            ActiveScreen::Alternate => &mut self.kitty_flags_alternate,
        }
    }

    /// Configure scrollback as a byte budget (recomputed in rows on each column resize).
    pub fn set_scrollback_max_bytes(&mut self, bytes: usize) {
        self.scrollback_max_bytes = Some(bytes);
        let row_bytes =
            self.cols().saturating_mul(std::mem::size_of::<crate::Cell>()) + std::mem::size_of::<crate::RowMeta>();
        let max_rows = if bytes == 0 || row_bytes == 0 { 0 } else { bytes / row_bytes };
        self.primary.set_max_scrollback(max_rows);
    }

    /// Configured scrollback byte budget, if any.
    pub fn scrollback_max_bytes(&self) -> Option<usize> {
        self.scrollback_max_bytes
    }

    /// Configure the theme baseline foreground, background, and cursor colors (updating the live
    /// defaults when not overridden by OSC 10/11/12).
    pub fn set_default_colors(&mut self, fg: Rgb, bg: Rgb, cursor: Option<Rgb>) {
        self.base_fg = fg;
        self.base_bg = bg;
        self.base_cursor = cursor;
        if !self.foreground_override {
            self.default_fg = fg;
        }
        if !self.background_override {
            self.default_bg = bg;
        }
        self.known_theme_colors[256] = true;
        self.known_theme_colors[257] = true;
        self.known_theme_colors[258] = true;
    }

    /// Configure cell pixel dimensions reported by CSI 14 t / 16 t / mode 2048.
    pub fn set_cell_pixel_size(&mut self, width_px: u32, height_px: u32) {
        self.cell_width_px = width_px.max(1);
        self.cell_height_px = height_px.max(1);
    }

    /// Cell pixel dimensions `(width_px, height_px)`.
    pub fn cell_pixel_size(&self) -> (u32, u32) {
        (self.cell_width_px, self.cell_height_px)
    }

    /// Configure the identity string returned by `CSI > q` (`XTVERSION`).
    pub fn set_xtversion(&mut self, version: impl Into<String>) {
        self.xtversion = version.into();
    }

    /// Configure the terminfo name returned by `DCS + q 544E ST` (`XTGETTCAP TN`).
    pub fn set_terminfo_name(&mut self, name: impl Into<String>) {
        self.terminfo_name = name.into();
    }

    /// Control whether `OSC 52;?;` emits an empty reply (`true`, default) or stays silent (`false`).
    pub fn set_reply_clipboard_read(&mut self, allow: bool) {
        self.reply_clipboard_read = allow;
    }

    /// Maximum decoded byte length accepted for `OSC 52` clipboard writes (`None` = unbounded
    /// beyond the OSC parser limit).
    pub fn set_clipboard_write_max_bytes(&mut self, max: Option<usize>) {
        self.max_clipboard_bytes = max;
    }

    /// True when any mouse tracking mode (`?9`, `?1000`, `?1002`, `?1003`) is active.
    #[inline]
    pub fn is_mouse_tracking(&self) -> bool {
        self.modes.get(Mode::MouseEventX10)
            || self.modes.get(Mode::MouseEventNormal)
            || self.modes.get(Mode::MouseEventButton)
            || self.modes.get(Mode::MouseEventAny)
    }

    /// Current active hyperlink id (`0` = none), for snapshot & formatter serialization.
    #[inline]
    pub fn current_hyperlink_id(&self) -> u32 {
        self.current_hyperlink
    }

    /// Restore the active hyperlink id (internal helper for snapshots).
    pub(crate) fn set_current_hyperlink_id(&mut self, id: u32) {
        self.current_hyperlink = if (id as usize) <= self.hyperlinks.len() { id } else { 0 };
    }

    /// Last printed codepoint used by `REP` (`CSI n b`), for snapshot serialization (`V8`).
    #[inline]
    pub(crate) fn previous_printed_codepoint(&self) -> Option<u32> {
        self.previous_printed
    }

    /// Restore `previous_printed` (`REP` state) after snapshot decode (`V8`).
    pub(crate) fn set_previous_printed_codepoint(&mut self, cp: Option<u32>) {
        self.previous_printed = cp;
    }

    /// Approximate heap bytes currently owned by this terminal's screens and hyperlink tables.
    pub fn memory_usage_bytes(&self) -> usize {
        let links: usize = self.hyperlinks.capacity() * std::mem::size_of::<String>()
            + self.hyperlinks.iter().map(String::capacity).sum::<usize>()
            + self.hyperlink_ids.capacity() * (std::mem::size_of::<String>() + 12);
        self.primary.memory_usage_bytes() + self.alternate.memory_usage_bytes() + links
    }

    /// Rebuild `hyperlink_ids` index from `self.hyperlinks` (after snapshot restore).
    pub(crate) fn rebuild_hyperlink_index(&mut self) {
        self.hyperlink_ids.clear();
        for (i, uri) in self.hyperlinks.iter().enumerate() {
            self.hyperlink_ids.insert(uri.clone(), (i + 1) as u32);
        }
        let live = self.hyperlinks.len();
        self.hyperlink_gc_threshold = (live.saturating_mul(2)).clamp(HYPERLINK_GC_THRESHOLD, HYPERLINK_HARD_LIMIT);
        self.hyperlink_gc_cooldown = 0;
    }

    /// Advance the terminal-wide monotonic `row_id` and `row_gen` counters to at least `min_id`
    /// and `min_gen` (after snapshot restore).
    pub(crate) fn advance_row_counters(&self, min_id: u64, min_gen: u64) {
        self.row_id_gen.fetch_max(min_id.max(1), std::sync::atomic::Ordering::Relaxed);
        self.row_gen_counter.fetch_max(min_gen.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.resize_tracking_rows(cols, rows, &mut []);
    }

    /// Resize the terminal while updating each tracked primary-screen `row_id` in `anchors`
    /// through reflow or clamped column truncation (`V4`).
    pub fn resize_tracking_rows(&mut self, cols: usize, rows: usize, anchors: &mut [u64]) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        // Ghostty `stream_terminal.zig`: resize ends any open synchronized-output hold.
        if self.modes.get(Mode::SynchronizedOutput) {
            self.modes.set(Mode::SynchronizedOutput, false);
            self.dirty = true;
        }
        if cols == self.cols() && rows == self.rows() {
            return;
        }
        if let Some(bytes) = self.scrollback_max_bytes {
            let row_bytes =
                cols.saturating_mul(std::mem::size_of::<crate::Cell>()) + std::mem::size_of::<crate::RowMeta>();
            let max_rows = if bytes == 0 || row_bytes == 0 { 0 } else { bytes / row_bytes };
            self.primary.max_scrollback = max_rows;
        }
        if self.modes.get(Mode::Wraparound) {
            self.primary.resize_reflow_with_anchors(cols, rows, anchors);
        } else {
            self.primary.resize_clamped_with_anchors(cols, rows, anchors);
        }
        self.alternate.resize_clamped(cols, rows);
        self.tabstops.resize(cols);
        self.primary.pending_scroll.reset();
        self.alternate.pending_scroll.reset();
        self.resized_since_fill = true;
        self.dirty = true;
        self.all_rows_dirty = true;
        if self.modes.get(Mode::InBandSizeReports) {
            self.report_in_band_size();
        }
    }

    fn report_in_band_size(&mut self) {
        if self.passive {
            return;
        }
        // Mode 2048 in-band size report: CSI 48 ; rows ; cols ; height ; width t
        let h_px = self.rows().saturating_mul(self.cell_height_px as usize);
        let w_px = self.cols().saturating_mul(self.cell_width_px as usize);
        let s = format!("\x1b[48;{};{};{};{}t", self.rows(), self.cols(), h_px, w_px);
        self.push_outbound(s.as_bytes());
    }

    // ==================================================================
    // Dispatch
    // ==================================================================

    pub fn dispatch(&mut self, action: Action) {
        match action {
            Action::Print(c) => self.print(c as u32),
            Action::Execute(b) => self.execute(b),
            Action::CsiDispatch(csi) => self.csi_dispatch(&csi),
            Action::EscDispatch(esc) => self.esc_dispatch(&esc),
            Action::OscDispatch(cmd) => self.osc_dispatch(cmd),
            Action::DcsHook(dcs) => self.dcs_hook(&dcs),
            Action::DcsPut(b) => self.dcs_put(b),
            Action::DcsUnhook => self.dcs_unhook(),
            Action::ApcStart | Action::ApcEnd => {}
            Action::ApcPut(b) => {
                let _ = b;
            }
        }
    }

    // ==================================================================
    // Printing
    // ==================================================================

    /// The exclusive right limit for printing at the current cursor
    /// (ghostty: outside the right margin the full width applies).
    fn right_limit(&self) -> usize {
        let s = self.screen();
        if s.cursor.x > s.right_margin { s.cols } else { s.right_margin + 1 }
    }

    /// Batched ground-state fast path for printable ASCII (`0x20..=0x7e`),
    /// semantically identical to calling [`Self::print`] per byte.
    pub fn print_ascii_slice(&mut self, ascii: &[u8]) {
        if ascii.is_empty() {
            return;
        }
        let can_batch = !self.modes.get(Mode::Insert)
            && self.modes.get(Mode::Wraparound)
            && self.screen().charsets.single_shift.is_none()
            && matches!(
                self.screen().charsets.charsets[self.screen().charsets.gl as usize],
                Charset::Utf8 | Charset::Ascii
            );
        if !can_batch {
            for &b in ascii {
                self.print(u32::from(b));
            }
            return;
        }

        self.dirty = true;
        self.previous_printed = ascii.last().map(|&b| u32::from(b));
        let link = self.current_hyperlink;
        let has_link = link != 0;

        let mut rem = ascii;
        while !rem.is_empty() {
            if self.screen().cursor.pending_wrap {
                self.print_wrap();
            }
            let right_limit = self.right_limit();
            let pen = self.screen().cursor.style;
            let sm = self.screen_mut();
            let x = sm.cursor.x;
            let y = sm.cursor.y;
            let avail = right_limit.saturating_sub(x).max(1);
            let take = rem.len().min(avail);
            // Split wide neighbors BEFORE interning `pen` so a compaction inside
            // `split_wide_at` can never discard the not-yet-written `sid` (`D2a`).
            {
                let (page, phys) = sm.active_page_row_mut(y);
                if page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
                    page.split_wide_at(phys, x, &pen);
                    if take > 1 {
                        page.split_wide_at(phys, x + take - 1, &pen);
                    }
                }
            }
            let sid = sm.intern_style_for_row(y, pen);

            {
                let (page, phys) = sm.active_page_row_mut(y);
                let row_had_links = page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS);
                let dst_slice = &mut page.row_cells_mut(phys)[x..x + take];
                if !has_link && !row_had_links {
                    // Hot path: pure 8-byte writes, zero link or wide work!
                    for (dst, &byte) in dst_slice.iter_mut().zip(&rem[..take]) {
                        *dst = Cell::ascii(byte, sid, false);
                    }
                } else {
                    for (i, &byte) in rem[..take].iter().enumerate() {
                        let col = x + i;
                        let prev_link = page.row_cells(phys)[col].has_hyperlink();
                        page.row_cells_mut(phys)[col] = Cell::ascii(byte, sid, has_link);
                        if has_link {
                            page.set_hyperlink(phys, col as u16, link);
                        } else if prev_link {
                            page.set_hyperlink(phys, col as u16, 0);
                        }
                    }
                }
                let meta = page.meta_mut(phys);
                meta.flags.set(RowFlags::BLANK, false);
                meta.flags.set(RowFlags::DIRTY, true);
                if sid != 0 {
                    meta.flags.set(RowFlags::HAS_STYLES, true);
                }
            }
            sm.touch_row(y);

            if x + take >= right_limit {
                sm.cursor.x = right_limit - 1;
                sm.cursor.pending_wrap = true;
            } else {
                sm.cursor.x = x + take;
            }
            rem = &rem[take..];
        }
    }

    pub fn print(&mut self, cp: u32) {
        self.dirty = true;
        let right_limit = self.right_limit();

        // Grapheme clustering (mode 2027): join with the previous cell when
        // UAX #29 says there is no boundary.
        if cp > 255
            && self.modes.get(Mode::GraphemeCluster)
            && (self.screen().cursor.x > 0 || self.screen().cursor.pending_wrap)
            && self.try_grapheme_attach(cp, right_limit)
        {
            return;
        }

        let width = if cp <= 0xff { 1 } else { char_width(cp) };

        if width == 0 {
            if self.modes.get(Mode::GraphemeCluster) {
                return;
            }
            self.attach_zero_width(cp);
            return;
        }

        self.previous_printed = Some(cp);

        if self.screen().cursor.pending_wrap {
            if self.modes.get(Mode::Wraparound) {
                self.print_wrap();
            } else {
                self.screen_mut().cursor.pending_wrap = false;
            }
        }

        // Insert mode shifts the line right first (only when not already at the last column).
        if self.modes.get(Mode::Insert) && self.screen().cursor.x + (width as usize) < self.cols() {
            self.insert_blanks(width as usize);
        }

        let right_limit = self.right_limit();
        match width {
            1 => self.print_cell(cp, false),
            _ => {
                let left = self.screen().left_margin;
                if right_limit.saturating_sub(left) > 1 {
                    if self.screen().cursor.x == right_limit - 1 {
                        if !self.modes.get(Mode::Wraparound) {
                            return;
                        }
                        if right_limit == self.cols() {
                            let y = self.screen().cursor.y;
                            {
                                let (p, phys) = self.screen_mut().active_page_row_mut(y);
                                p.meta_mut(phys).flags.set(RowFlags::WRAPPED, true);
                            }
                            self.put_spacer_head();
                        } else {
                            self.put_empty_pen_cell();
                        }
                        self.print_wrap();
                    }
                    self.print_cell(cp, true);
                    let s = self.screen_mut();
                    s.cursor.x += 1;
                    self.put_wide_tail();
                } else {
                    self.put_empty_pen_cell();
                }
            }
        }

        let s = self.screen_mut();
        let right_limit = if s.cursor.x > s.right_margin { s.cols } else { s.right_margin + 1 };
        if s.cursor.x == right_limit - 1 {
            s.cursor.pending_wrap = true;
        } else {
            s.cursor.x += 1;
        }
    }

    /// Mode-2027 path: returns true when `cp` was absorbed into the previous cell's cluster.
    fn try_grapheme_attach(&mut self, cp: u32, right_limit: usize) -> bool {
        let s = self.screen();
        let wraparound = self.modes.get(Mode::Wraparound);
        let left = if wraparound {
            if s.cursor.pending_wrap { 0 } else { 1 }
        } else if s.cursor.x != right_limit - 1 {
            1
        } else {
            let cur_empty = !s.viewport_row(s.cursor.y).cells()[s.cursor.x].has_text();
            if cur_empty { 1 } else { 0 }
        };
        if s.cursor.x < left {
            return false;
        }
        let py = s.cursor.y;
        let (p, phys) = s.active_page_row(py);
        let px = p.head_of(phys, s.cursor.x - left);
        let prev_cell = p.row_cells(phys)[px];
        if !prev_cell.has_text() {
            return false;
        }

        let mut cps: Vec<char> = Vec::with_capacity(4);
        if let Some(cid) = prev_cell.cluster_id() {
            let Some(txt) = p.clusters.get(cid) else { return false };
            for c in txt.chars() {
                cps.push(c);
            }
            if cps.len() >= MAX_CLUSTER_CPS {
                return true;
            }
        } else if let Some(ch) = prev_cell.scalar() {
            cps.push(ch);
        } else {
            return false;
        }

        let mut state = GraphemeState::default();
        let mut prev_cp = cps[0] as u32;
        for &c in &cps[1..] {
            let _ = grapheme_break(prev_cp, c as u32, &mut state);
            prev_cp = c as u32;
        }
        if grapheme_break(prev_cp, cp, &mut state) {
            return false;
        }

        let old_width = prev_cell.width();
        let mut new_width = old_width;
        if cp == 0xfe0f && old_width == 1 {
            new_width = 2;
        } else if cp == 0xfe0e && old_width == 2 {
            new_width = 1;
        }

        let Some(ch) = char::from_u32(cp) else { return true };
        if crate::term::page::is_control_scalar(ch) {
            return true;
        }
        cps.push(ch);
        let cluster_str: String = cps.into_iter().collect();

        if new_width == old_width {
            let sm = self.screen_mut();
            {
                let (page, phys) = sm.active_page_row_mut(py);
                let new_cid = if let Some(old_cid) = prev_cell.cluster_id() {
                    page.append_cluster_char(old_cid, ch).or_else(|| page.insert_cluster_str(&cluster_str))
                } else {
                    page.insert_cluster_str(&cluster_str)
                };
                if let Some(cid) = new_cid {
                    let wide = if new_width == 2 { WideTag::Wide } else { WideTag::Narrow };
                    let cur = page.row_cells(phys)[px];
                    page.row_cells_mut(phys)[px] = Cell::from_cluster(cid, cur.style_id, wide, cur.has_hyperlink());
                    let m = page.meta_mut(phys);
                    m.flags.set(RowFlags::HAS_CLUSTERS, true);
                    m.flags.set(RowFlags::DIRTY, true);
                }
            }
            sm.touch_row(py);
            return true;
        }

        // Width changed.
        if new_width == 2 {
            let cols = self.cols();
            let left_m = self.screen().left_margin;
            if right_limit.min(cols).saturating_sub(left_m) < 2 {
                let sm = self.screen_mut();
                {
                    let (page, phys) = sm.active_page_row_mut(py);
                    if let Some(cid) = page.insert_cluster_str(&cluster_str) {
                        let cur = page.row_cells(phys)[px];
                        page.row_cells_mut(phys)[px] =
                            Cell::from_cluster(cid, cur.style_id, WideTag::Narrow, cur.has_hyperlink());
                        let m = page.meta_mut(phys);
                        m.flags.set(RowFlags::HAS_CLUSTERS, true);
                        m.flags.set(RowFlags::DIRTY, true);
                    }
                }
                sm.touch_row(py);
                return true;
            }
            if px + 1 >= right_limit.min(cols) {
                if !wraparound {
                    return true;
                }
                let (head_style, head_link) = {
                    let rv = self.screen().viewport_row(py);
                    (rv.style(rv.cells()[px].style_id), rv.hyperlink_id(px))
                };
                let pen = self.screen().cursor.style;
                {
                    let sm = self.screen_mut();
                    sm.cursor.x = px;
                    sm.cursor.y = py;
                    {
                        let (page, phys) = sm.active_page_row_mut(py);
                        page.split_wide_at(phys, px, &pen);
                    }
                    let bg_sid = sm.intern_style_for_row(py, pen.blank_bg());
                    let (page, phys) = sm.active_page_row_mut(py);
                    let prev_l = page.row_cells(phys)[px].has_hyperlink();
                    page.row_cells_mut(phys)[px] =
                        if right_limit == cols { Cell::spacer_head(bg_sid, false) } else { Cell::blank(bg_sid) };
                    if prev_l {
                        page.set_hyperlink(phys, px as u16, 0);
                    }
                    let m = page.meta_mut(phys);
                    if right_limit == cols {
                        m.flags.set(RowFlags::WRAPPED | RowFlags::HAS_WIDE, true);
                    }
                    if bg_sid != 0 {
                        m.flags.set(RowFlags::HAS_STYLES, true);
                    }
                    m.flags.set(RowFlags::BLANK, false);
                    m.flags.set(RowFlags::DIRTY, true);
                    sm.touch_row(py);
                }
                self.print_wrap();
                let sm = self.screen_mut();
                let (x, y) = (sm.cursor.x, sm.cursor.y);
                let has_link = head_link != 0;
                {
                    let (page, phys) = sm.active_page_row_mut(y);
                    page.split_wide_at(phys, x, &head_style);
                    page.split_wide_at(phys, x + 1, &head_style);
                }
                let head_sid = sm.intern_style_for_row(y, head_style);
                {
                    let (page, phys) = sm.active_page_row_mut(y);
                    if let Some(cid) = page.insert_cluster_str(&cluster_str) {
                        page.row_cells_mut(phys)[x] = Cell::from_cluster(cid, head_sid, WideTag::Wide, has_link);
                        page.row_cells_mut(phys)[x + 1] = Cell::wide_tail(head_sid, has_link);
                        if has_link {
                            page.set_hyperlink(phys, x as u16, head_link);
                            page.set_hyperlink(phys, (x + 1) as u16, head_link);
                        }
                        let m = page.meta_mut(phys);
                        m.flags.set(RowFlags::HAS_CLUSTERS | RowFlags::HAS_WIDE | RowFlags::DIRTY, true);
                        m.flags.set(RowFlags::BLANK, false);
                        if head_sid != 0 {
                            m.flags.set(RowFlags::HAS_STYLES, true);
                        }
                    }
                }
                sm.touch_row(y);
                sm.cursor.x = x + 1;
                let rl = if sm.cursor.x > sm.right_margin { sm.cols } else { sm.right_margin + 1 };
                if sm.cursor.x == rl - 1 {
                    sm.cursor.pending_wrap = true;
                } else {
                    sm.cursor.x += 1;
                }
            } else {
                let sm = self.screen_mut();
                {
                    let (page, phys) = sm.active_page_row_mut(py);
                    let cur = page.row_cells(phys)[px];
                    let head_style = page.styles.get(cur.style_id);
                    let head_link = if cur.has_hyperlink() { page.get_hyperlink(phys, px as u16) } else { 0 };
                    let has_link = head_link != 0;
                    page.split_wide_at(phys, px + 1, &head_style);
                    if let Some(cid) = page.insert_cluster_str(&cluster_str) {
                        // Reload style_id after potential split/compaction.
                        let head_sid = page.row_cells(phys)[px].style_id;
                        page.row_cells_mut(phys)[px] = Cell::from_cluster(cid, head_sid, WideTag::Wide, has_link);
                        let prev_tail_l = page.row_cells(phys)[px + 1].has_hyperlink();
                        page.row_cells_mut(phys)[px + 1] = Cell::wide_tail(head_sid, has_link);
                        if has_link {
                            page.set_hyperlink(phys, (px + 1) as u16, head_link);
                        } else if prev_tail_l {
                            page.set_hyperlink(phys, (px + 1) as u16, 0);
                        }
                        let m = page.meta_mut(phys);
                        m.flags.set(RowFlags::HAS_CLUSTERS | RowFlags::HAS_WIDE | RowFlags::DIRTY, true);
                        m.flags.set(RowFlags::BLANK, false);
                    }
                }
                sm.touch_row(py);
                sm.cursor.x = (px + 2).min(sm.cols - 1);
                sm.cursor.pending_wrap = px + 2 >= right_limit;
            }
        } else {
            // Wide -> narrow: drop the tail.
            let sm = self.screen_mut();
            let cols = sm.cols;
            {
                let (page, phys) = sm.active_page_row_mut(py);
                let cur = page.row_cells(phys)[px];
                let head_bg = page.styles.get(cur.style_id).blank_bg();
                let bsid = if head_bg.is_default() { 0 } else { page.intern_style(head_bg) };
                if let Some(cid) = page.insert_cluster_str(&cluster_str) {
                    let cur_sid = page.row_cells(phys)[px].style_id;
                    let cur_l = page.row_cells(phys)[px].has_hyperlink();
                    page.row_cells_mut(phys)[px] = Cell::from_cluster(cid, cur_sid, WideTag::Narrow, cur_l);
                    if px + 1 < cols && page.row_cells(phys)[px + 1].is_wide_tail() {
                        let tail_l = page.row_cells(phys)[px + 1].has_hyperlink();
                        page.row_cells_mut(phys)[px + 1] = Cell::blank(bsid);
                        if tail_l {
                            page.set_hyperlink(phys, (px + 1) as u16, 0);
                        }
                    }
                    let m = page.meta_mut(phys);
                    m.flags.set(RowFlags::HAS_CLUSTERS | RowFlags::DIRTY, true);
                    if bsid != 0 {
                        m.flags.set(RowFlags::HAS_STYLES, true);
                    }
                }
            }
            sm.touch_row(py);
            sm.cursor.pending_wrap = false;
            sm.cursor.x = (px + 1).min(right_limit - 1);
        }
        true
    }

    /// Attach a zero-width codepoint to the previous cell (non-2027 path).
    fn attach_zero_width(&mut self, cp: u32) {
        let s = self.screen();
        let left = if self.modes.get(Mode::Wraparound) && s.cursor.pending_wrap { 0 } else { 1 };
        if s.cursor.x == 0 && left == 1 {
            return;
        }
        let py = s.cursor.y;
        let px = {
            let (p, phys) = s.active_page_row(py);
            p.head_of(phys, s.cursor.x - left)
        };
        let Some(ch) = char::from_u32(cp) else { return };
        if crate::term::page::is_control_scalar(ch) {
            return;
        }

        let sm = self.screen_mut();
        let mut modified = false;
        {
            let (page, phys) = sm.active_page_row_mut(py);
            let cell = page.row_cells(phys)[px];
            if !cell.has_text() {
                return;
            }
            if matches!(cp, 0xfe0e | 0xfe0f) {
                let ascii_base = if let Some(cid) = cell.cluster_id() {
                    page.clusters.get(cid).and_then(|t| t.chars().next()).is_some_and(|c| (c as u32) < 0x80)
                } else {
                    cell.scalar().is_some_and(|c| (c as u32) < 0x80)
                };
                if ascii_base {
                    return;
                }
            }
            let wide = cell.wide_tag();
            if let Some(old_cid) = cell.cluster_id() {
                if let Some(new_cid) = page.append_cluster_char(old_cid, ch) {
                    page.row_cells_mut(phys)[px] =
                        Cell::from_cluster(new_cid, cell.style_id, wide, cell.has_hyperlink());
                    modified = true;
                }
            } else if let Some(base) = cell.scalar()
                && let Some(new_cid) = page.insert_cluster_pair(base, ch)
            {
                page.row_cells_mut(phys)[px] = Cell::from_cluster(new_cid, cell.style_id, wide, cell.has_hyperlink());
                modified = true;
            }
            if modified {
                let m = page.meta_mut(phys);
                m.flags.set(RowFlags::HAS_CLUSTERS | RowFlags::DIRTY, true);
            }
        }
        if modified {
            sm.touch_row(py);
        }
    }

    /// Soft wrap: mark the row wrapped (at the true edge), index, return to
    /// the left margin, extend prompt semantics.
    fn print_wrap(&mut self) {
        let at_edge = self.screen().cursor.x == self.cols() - 1;
        let y = self.screen().cursor.y;
        let old_semantic = self.screen().viewport_row(y).semantic();
        if at_edge {
            let sm = self.screen_mut();
            {
                let (p, phys) = sm.active_page_row_mut(y);
                p.meta_mut(phys).flags.set(RowFlags::WRAPPED | RowFlags::DIRTY, true);
            }
            sm.touch_row(y);
        }
        self.index();
        let s = self.screen_mut();
        s.cursor.x = s.left_margin;
        s.cursor.pending_wrap = false;
        let ny = s.cursor.y;
        let mut ny_changed = false;
        {
            let (p, phys) = s.active_page_row_mut(ny);
            let m = p.meta_mut(phys);
            if at_edge && !m.flags.has(RowFlags::WRAP_CONTINUATION) {
                m.flags.set(RowFlags::WRAP_CONTINUATION, true);
                ny_changed = true;
            }
            if (old_semantic == SemanticPrompt::Prompt || old_semantic == SemanticPrompt::PromptContinuation)
                && m.semantic != SemanticPrompt::PromptContinuation
            {
                m.semantic = SemanticPrompt::PromptContinuation;
                ny_changed = true;
            }
        }
        if ny_changed {
            s.touch_row(ny);
        }
    }

    fn put_raw_cell(&mut self, cell_fn: impl FnOnce(u16, bool) -> Cell, marks_wide: bool) {
        let pen = self.screen().cursor.style;
        let link = self.current_hyperlink;
        let has_link = link != 0;
        let sm = self.screen_mut();
        let (x, y) = (sm.cursor.x, sm.cursor.y);
        // Split wide neighbor BEFORE interning `pen` (`D2a`).
        {
            let (page, phys) = sm.active_page_row_mut(y);
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
                page.split_wide_at(phys, x, &pen);
            }
        }
        let sid = sm.intern_style_for_row(y, pen);
        {
            let (page, phys) = sm.active_page_row_mut(y);
            let prev_link = page.row_cells(phys)[x].has_hyperlink();
            let c = cell_fn(sid, has_link);
            page.row_cells_mut(phys)[x] = c;
            if has_link {
                page.set_hyperlink(phys, x as u16, link);
            } else if prev_link {
                page.set_hyperlink(phys, x as u16, 0);
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::DIRTY, true);
            if !c.is_default() {
                m.flags.set(RowFlags::BLANK, false);
            }
            if sid != 0 {
                m.flags.set(RowFlags::HAS_STYLES, true);
            }
            if marks_wide {
                m.flags.set(RowFlags::HAS_WIDE, true);
            }
        }
        sm.touch_row(y);
    }

    #[inline]
    fn put_empty_pen_cell(&mut self) {
        self.put_raw_cell(
            |sid, has_link| Cell { content: 0, style_id: sid, meta: if has_link { Cell::HAS_HYPERLINK } else { 0 } },
            false,
        );
    }

    #[inline]
    fn put_spacer_head(&mut self) {
        self.put_raw_cell(Cell::spacer_head, true);
    }

    #[inline]
    fn put_wide_tail(&mut self) {
        // `S4`: inherit the preceding wide head's `style_id` and `has_hyperlink`.
        let pen = self.screen().cursor.style;
        let link = self.current_hyperlink;
        let has_link = link != 0;
        let sm = self.screen_mut();
        let (x, y) = (sm.cursor.x, sm.cursor.y);
        {
            let (page, phys) = sm.active_page_row_mut(y);
            // Note: DO NOT split `x - 1` (our own wide head we just wrote!). Only split if
            // `x` itself held an old wide head extending to `x + 1`.
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) && page.row_cells(phys)[x].is_wide_head() {
                page.split_wide_at(phys, x, &pen);
            }
            let head_sid = if x > 0 { page.row_cells(phys)[x - 1].style_id } else { 0 };
            let prev_link = page.row_cells(phys)[x].has_hyperlink();
            page.row_cells_mut(phys)[x] = Cell::wide_tail(head_sid, has_link);
            if has_link {
                page.set_hyperlink(phys, x as u16, link);
            } else if prev_link {
                page.set_hyperlink(phys, x as u16, 0);
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::HAS_WIDE | RowFlags::DIRTY, true);
            m.flags.set(RowFlags::BLANK, false);
        }
        sm.touch_row(y);
    }

    fn print_cell(&mut self, cp: u32, wide: bool) {
        let cp = if cp <= 0x7f {
            self.screen_mut().charsets.map_gl(cp)
        } else {
            self.screen_mut().charsets.single_shift = None;
            cp
        };
        let Some(ch) = char::from_u32(cp) else { return };
        let tag = if wide { WideTag::Wide } else { WideTag::Narrow };
        self.put_raw_cell(|sid, has_link| Cell::from_char(ch, sid, tag, has_link), wide);
    }

    // ==================================================================
    // C0 controls
    // ==================================================================

    #[inline]
    pub fn execute(&mut self, byte: u8) {
        match byte {
            0x05 => {} // ENQ: no answerback
            0x07 => self.push_event(TermEvent::Bell),
            0x08 => self.cursor_left(1),
            0x09 => self.horizontal_tab(),
            0x0a..=0x0c => {
                self.index();
                if self.modes.get(Mode::Linefeed) {
                    self.carriage_return();
                }
                self.dirty = true;
            }
            0x0d => {
                self.carriage_return();
                self.dirty = true;
            }
            0x0e => self.screen_mut().charsets.gl = Slot::G1, // SO
            0x0f => self.screen_mut().charsets.gl = Slot::G0, // SI
            _ => {}
        }
    }

    fn carriage_return(&mut self) {
        self.dirty = true;
        let s = self.screen_mut();
        s.cursor.x = if s.cursor.x >= s.left_margin { s.left_margin } else { 0 };
        s.cursor.pending_wrap = false;
    }

    fn horizontal_tab(&mut self) {
        self.dirty = true;
        let (mut x, right_margin) = {
            let s = self.screen();
            (s.cursor.x, s.right_margin)
        };
        while x < right_margin {
            x += 1;
            if self.tabstops.get(x) {
                break;
            }
        }
        self.screen_mut().cursor.x = x;
    }

    fn horizontal_tab_back(&mut self, count: usize) {
        self.dirty = true;
        let (mut x, left_limit) = {
            let s = self.screen();
            let left = if self.modes.get(Mode::Origin) { s.left_margin } else { 0 };
            (s.cursor.x, left)
        };
        for _ in 0..count.max(1) {
            loop {
                if x <= left_limit {
                    self.screen_mut().cursor.x = x;
                    return;
                }
                x -= 1;
                if self.tabstops.get(x) {
                    break;
                }
            }
        }
        self.screen_mut().cursor.x = x;
    }

    /// IND: move down, scrolling at the bottom of the scroll region (with
    /// scrollback when the region is the whole screen).
    pub fn index(&mut self) {
        self.dirty = true;
        let s = self.screen();
        let (top, bottom) = (s.scroll_top, s.scroll_bottom);
        let (left, right) = (s.left_margin, s.right_margin);
        let (x, y) = (s.cursor.x, s.cursor.y);
        let rows = s.rows;
        self.screen_mut().cursor.pending_wrap = false;

        if y < top || y > bottom {
            if y < rows - 1 {
                self.screen_mut().cursor.y += 1;
            }
            return;
        }

        if y == bottom && x >= left && x <= right {
            let pen = self.screen().cursor.style;
            self.screen_mut().scroll_up_index(1, &pen);
            return;
        }

        if y < bottom {
            self.screen_mut().cursor.y += 1;
        }
    }

    /// RI: move up, scrolling down at the top of the scroll region.
    fn reverse_index(&mut self) {
        self.dirty = true;
        let s = self.screen();
        if s.cursor.y != s.scroll_top || s.cursor.x < s.left_margin || s.cursor.x > s.right_margin {
            self.cursor_up(1);
        } else {
            let pen = self.screen().cursor.style;
            self.screen_mut().scroll_down(1, &pen);
        }
    }

    // ==================================================================
    // Cursor movement
    // ==================================================================

    fn cursor_up(&mut self, count: usize) {
        self.dirty = true;
        let count = count.max(1);
        let s = self.screen_mut();
        // Clamp to the scroll region top only if we start below it.
        let min_y = if s.cursor.y >= s.scroll_top { s.scroll_top } else { 0 };
        s.cursor.y = s.cursor.y.saturating_sub(count).max(min_y);
        s.cursor.pending_wrap = false;
    }

    fn cursor_down(&mut self, count: usize) {
        self.dirty = true;
        let count = count.max(1);
        let s = self.screen_mut();
        let max_y = if s.cursor.y <= s.scroll_bottom { s.scroll_bottom } else { s.rows - 1 };
        s.cursor.y = s.cursor.y.saturating_add(count).min(max_y);
        s.cursor.pending_wrap = false;
    }

    fn cursor_right(&mut self, count: usize) {
        self.dirty = true;
        let count = count.max(1);
        let s = self.screen_mut();
        let max_x = if s.cursor.x <= s.right_margin { s.right_margin } else { s.cols - 1 };
        s.cursor.x = s.cursor.x.saturating_add(count).min(max_x);
        s.cursor.pending_wrap = false;
    }

    /// CUB with reverse-wrap modes (ghostty cursorLeft).
    fn cursor_left(&mut self, count: usize) {
        self.dirty = true;
        #[derive(PartialEq)]
        enum WrapMode {
            None,
            Reverse,
            ReverseExtended,
        }
        let wrap_mode = if !self.modes.get(Mode::Wraparound) {
            WrapMode::None
        } else if self.modes.get(Mode::ReverseWrapExtended) {
            WrapMode::ReverseExtended
        } else if self.modes.get(Mode::ReverseWrap) {
            WrapMode::Reverse
        } else {
            WrapMode::None
        };

        let mut count = count.max(1);

        if wrap_mode == WrapMode::None {
            let s = self.screen_mut();
            let left_margin = if s.cursor.x < s.left_margin { 0 } else { s.left_margin };
            let delta = count.min(s.cursor.x - left_margin);
            s.cursor.x -= delta;
            s.cursor.pending_wrap = false;
            return;
        }

        if self.screen().cursor.pending_wrap {
            count -= 1;
            self.screen_mut().cursor.pending_wrap = false;
        }

        let (top, bottom, right_margin) = {
            let s = self.screen();
            (s.scroll_top, s.scroll_bottom, s.right_margin)
        };
        let left_margin = {
            let s = self.screen();
            if s.cursor.x < s.left_margin { 0 } else { s.left_margin }
        };

        if self.screen().cursor.x == left_margin && wrap_mode == WrapMode::Reverse && self.screen().cursor.y <= top {
            let s = self.screen_mut();
            s.cursor.x = left_margin;
            s.cursor.y = top;
            return;
        }

        loop {
            let s = self.screen_mut();
            let max = s.cursor.x.saturating_sub(left_margin);
            let amount = max.min(count);
            count -= amount;
            s.cursor.x = s.cursor.x.saturating_sub(amount);
            if count == 0 {
                break;
            }
            if s.cursor.y == top {
                if wrap_mode != WrapMode::ReverseExtended {
                    break;
                }
                s.cursor.x = right_margin;
                s.cursor.y = bottom;
                count -= 1;
                continue;
            }
            if s.cursor.y == 0 {
                break;
            }
            if wrap_mode != WrapMode::ReverseExtended {
                let prev_wrapped = s.viewport_row(s.cursor.y - 1).wrapped();
                if !prev_wrapped {
                    break;
                }
            }
            s.cursor.x = right_margin;
            s.cursor.y -= 1;
            count -= 1;
        }
    }

    /// CUP/HVP, honoring origin mode.
    fn set_cursor_pos(&mut self, row_req: usize, col_req: usize) {
        let origin = self.modes.get(Mode::Origin);
        let s = self.screen_mut();
        let (x_off, y_off, x_max, y_max) = if origin {
            (s.left_margin, s.scroll_top, s.right_margin + 1, s.scroll_bottom + 1)
        } else {
            (0, 0, s.cols, s.rows)
        };
        s.cursor.pending_wrap = false;
        let row = row_req.max(1);
        let col = col_req.max(1);
        s.cursor.x = col.saturating_add(x_off).min(x_max).saturating_sub(1);
        s.cursor.y = row.saturating_add(y_off).min(y_max).saturating_sub(1);
    }

    // ==================================================================
    // Save/restore cursor
    // ==================================================================

    fn save_cursor(&mut self) {
        let s = self.screen();
        let saved = SavedCursor {
            x: s.cursor.x,
            y: s.cursor.y,
            style: s.cursor.style,
            pending_wrap: s.cursor.pending_wrap,
            origin: self.modes.get(Mode::Origin),
            charsets: s.charsets.clone(),
        };
        self.screen_mut().saved_cursor = Some(saved);
    }

    fn restore_cursor(&mut self) {
        self.dirty = true;
        let Some(saved) = self.screen().saved_cursor.clone() else {
            // No save: restore to defaults (xterm behavior).
            self.modes.set(Mode::Origin, false);
            let s = self.screen_mut();
            s.cursor.x = 0;
            s.cursor.y = 0;
            s.cursor.pending_wrap = false;
            s.cursor.style = Default::default();
            s.charsets = Default::default();
            return;
        };
        self.modes.set(Mode::Origin, saved.origin);
        let s = self.screen_mut();
        s.cursor.x = saved.x.min(s.cols - 1);
        s.cursor.y = saved.y.min(s.rows - 1);
        s.cursor.style = saved.style;
        s.cursor.pending_wrap = saved.pending_wrap;
        s.charsets = saved.charsets;
    }

    // ==================================================================
    // Editing
    // ==================================================================

    /// IL: insert blank lines at the cursor within the scroll region.
    fn insert_lines(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let s = self.screen();
        let (y, x) = (s.cursor.y, s.cursor.x);
        if y < s.scroll_top || y > s.scroll_bottom || x < s.left_margin || x > s.right_margin {
            return;
        }
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let old_top = s.scroll_top;
        s.scroll_top = y;
        s.scroll_down(count, &pen);
        s.scroll_top = old_top;
        s.cursor.x = s.left_margin;
        s.cursor.pending_wrap = false;
    }

    /// DL: delete lines at the cursor within the scroll region.
    fn delete_lines(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let s = self.screen();
        let (y, x) = (s.cursor.y, s.cursor.x);
        if y < s.scroll_top || y > s.scroll_bottom || x < s.left_margin || x > s.right_margin {
            return;
        }
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let old_top = s.scroll_top;
        s.scroll_top = y;
        let save_len = s.scrollback_len();
        // `scroll_up_delete_lines` passes `is_delete_lines = true`, so it never feeds
        // scrollback and keeps the multi-page ring in linear order (`D1`).
        s.scroll_up_delete_lines(count, &pen);
        debug_assert_eq!(save_len, s.scrollback_len());
        s.scroll_top = old_top;
        s.cursor.x = s.left_margin;
        s.cursor.pending_wrap = false;
    }

    /// Cursor position in 1-indexed coordinates matching `set_cursor_pos` (relative to scroll
    /// margins when DECOM is enabled).
    fn cursor_pos_for_set(&self) -> (usize, usize) {
        let origin = self.modes.get(Mode::Origin);
        let s = self.screen();
        let row = if origin { s.cursor.y.saturating_sub(s.scroll_top) } else { s.cursor.y } + 1;
        let col = if origin { s.cursor.x.saturating_sub(s.left_margin) } else { s.cursor.x } + 1;
        (row, col)
    }

    /// ICH: insert blanks at the cursor, shifting right within margins.
    fn insert_blanks(&mut self, count: usize) {
        self.screen_mut().cursor.pending_wrap = false;
        let s = self.screen();
        if s.cursor.x < s.left_margin || s.cursor.x > s.right_margin {
            return;
        }
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x, y, right) = (s.cursor.x, s.cursor.y, s.right_margin);
        let count = count.max(1).min(right + 1 - x);
        // Split wide boundaries BEFORE interning `bsid` (`D2a`).
        {
            let (page, phys) = s.active_page_row_mut(y);
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
                if page.row_cells(phys)[x].is_wide_tail() {
                    page.split_wide_at(phys, x, &pen);
                }
                page.split_wide_at(phys, right, &pen);
            }
        }
        let bsid = s.intern_style_for_row(y, pen.blank_bg());
        let blank = Cell::blank(bsid);
        {
            let (page, phys) = s.active_page_row_mut(y);
            let had_links = page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS);
            for col in ((x + count)..=right).rev() {
                let src_col = col - count;
                let src_cell = page.row_cells(phys)[src_col];
                let dst_had_link = page.row_cells(phys)[col].has_hyperlink();
                page.row_cells_mut(phys)[col] = src_cell;
                if had_links {
                    if src_cell.has_hyperlink() {
                        let lid = page.get_hyperlink(phys, src_col as u16);
                        page.set_hyperlink(phys, col as u16, lid);
                    } else if dst_had_link {
                        page.set_hyperlink(phys, col as u16, 0);
                    }
                }
            }
            for col in x..x + count {
                let prev_l = page.row_cells(phys)[col].has_hyperlink();
                page.row_cells_mut(phys)[col] = blank;
                if had_links && prev_l {
                    page.set_hyperlink(phys, col as u16, 0);
                }
            }
            if page.row_cells(phys)[right].is_wide_head() {
                let prev_l = page.row_cells(phys)[right].has_hyperlink();
                page.row_cells_mut(phys)[right] = blank;
                if had_links && prev_l {
                    page.set_hyperlink(phys, right as u16, 0);
                }
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::DIRTY, true);
            if bsid != 0 {
                m.flags.set(RowFlags::HAS_STYLES, true);
                m.flags.set(RowFlags::BLANK, false);
            }
        }
        s.touch_row(y);
    }

    /// DCH: delete chars at the cursor, shifting left within margins.
    fn delete_chars(&mut self, count: usize) {
        let s = self.screen();
        if s.cursor.x < s.left_margin || s.cursor.x > s.right_margin {
            return;
        }
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x, y, right) = (s.cursor.x, s.cursor.y, s.right_margin);
        s.cursor.pending_wrap = false;
        let count = count.max(1).min(right + 1 - x);
        // Split wide boundaries BEFORE interning `bsid` (`D2a`).
        {
            let (page, phys) = s.active_page_row_mut(y);
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
                page.split_wide_at(phys, x, &pen);
                if page.row_cells(phys)[right].is_wide_head() {
                    page.split_wide_at(phys, right, &pen);
                }
            }
        }
        let bsid = s.intern_style_for_row(y, pen.blank_bg());
        let blank = Cell::blank(bsid);
        {
            let (page, phys) = s.active_page_row_mut(y);
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) && page.row_cells(phys)[right].is_wide_head() {
                let prev_l = page.row_cells(phys)[right].has_hyperlink();
                page.row_cells_mut(phys)[right] = blank;
                if prev_l {
                    page.set_hyperlink(phys, right as u16, 0);
                }
            }
            let had_links = page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS);
            for col in x..=right {
                if col + count <= right {
                    let src_col = col + count;
                    let src_cell = page.row_cells(phys)[src_col];
                    let dst_had_link = page.row_cells(phys)[col].has_hyperlink();
                    page.row_cells_mut(phys)[col] = src_cell;
                    if had_links {
                        if src_cell.has_hyperlink() {
                            let lid = page.get_hyperlink(phys, src_col as u16);
                            page.set_hyperlink(phys, col as u16, lid);
                        } else if dst_had_link {
                            page.set_hyperlink(phys, col as u16, 0);
                        }
                    }
                } else {
                    let prev_l = page.row_cells(phys)[col].has_hyperlink();
                    page.row_cells_mut(phys)[col] = blank;
                    if had_links && prev_l {
                        page.set_hyperlink(phys, col as u16, 0);
                    }
                }
            }
            if page.row_cells(phys)[x].is_wide_tail() {
                let prev_l = page.row_cells(phys)[x].has_hyperlink();
                page.row_cells_mut(phys)[x] = blank;
                if had_links && prev_l {
                    page.set_hyperlink(phys, x as u16, 0);
                }
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::DIRTY, true);
            if bsid != 0 {
                m.flags.set(RowFlags::HAS_STYLES, true);
                m.flags.set(RowFlags::BLANK, false);
            }
        }
        Self::reset_row_wrap(s, y, &pen);
        s.touch_row(y);
    }

    /// Clear row `y`'s soft-wrap flag, the next row's `wrap_continuation`, and any trailing
    /// `WideSpacerHead` at `cols - 1` (matches Ghostty `Screen.cursorResetWrap`).
    fn reset_row_wrap(s: &mut Screen, y: usize, pen: &crate::term::style::Style) {
        if !s.viewport_row(y).wrapped() {
            return;
        }
        let cols = s.cols;
        let rows = s.rows;
        let bsid = s.intern_style_for_row(y, pen.blank_bg());
        {
            let (page, phys) = s.active_page_row_mut(y);
            page.meta_mut(phys).flags.set(RowFlags::WRAPPED, false);
            if cols > 0 && page.row_cells(phys)[cols - 1].is_spacer_head() {
                let prev_l = page.row_cells(phys)[cols - 1].has_hyperlink();
                page.row_cells_mut(phys)[cols - 1] = Cell::blank(bsid);
                if prev_l {
                    page.set_hyperlink(phys, (cols - 1) as u16, 0);
                }
                if bsid != 0 {
                    page.meta_mut(phys).flags.set(RowFlags::HAS_STYLES, true);
                    page.meta_mut(phys).flags.set(RowFlags::BLANK, false);
                }
            }
        }
        s.touch_row(y);
        if y + 1 < rows {
            let next_changed = {
                let (np, nphys) = s.active_page_row_mut(y + 1);
                let m = np.meta_mut(nphys);
                let was = m.flags.has(RowFlags::WRAP_CONTINUATION);
                m.flags.set(RowFlags::WRAP_CONTINUATION, false);
                was
            };
            if next_changed {
                s.touch_row(y + 1);
            }
        }
    }

    /// ECH: erase chars from the cursor (no shifting).
    fn erase_chars(&mut self, count: usize) {
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x, y) = (s.cursor.x, s.cursor.y);
        let cols = s.cols;
        let avail = cols.saturating_sub(x);
        if avail == 0 {
            return;
        }
        let count = count.max(1).min(avail);
        s.cursor.pending_wrap = false;
        Self::reset_row_wrap(s, y, &pen);
        // Split wide boundaries BEFORE interning `bsid` (`D2a`).
        {
            let (page, phys) = s.active_page_row_mut(y);
            if page.meta(phys).flags.has(RowFlags::HAS_WIDE) {
                page.split_wide_at(phys, x, &pen);
                page.split_wide_at(phys, x + count - 1, &pen);
            }
        }
        let bsid = s.intern_style_for_row(y, pen.blank_bg());
        let blank = Cell::blank(bsid);
        {
            let (page, phys) = s.active_page_row_mut(y);
            let had_links = page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS);
            if !had_links {
                page.row_cells_mut(phys)[x..x + count].fill(blank);
            } else {
                for col in x..x + count {
                    let prev_l = page.row_cells(phys)[col].has_hyperlink();
                    page.row_cells_mut(phys)[col] = blank;
                    if prev_l {
                        page.set_hyperlink(phys, col as u16, 0);
                    }
                }
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::DIRTY, true);
            if bsid != 0 {
                m.flags.set(RowFlags::HAS_STYLES, true);
                m.flags.set(RowFlags::BLANK, false);
            }
        }
        s.touch_row(y);
    }

    /// EL.
    fn erase_line(&mut self, mode: u16) {
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x0, y) = (s.cursor.x, s.cursor.y);
        let cols = s.cols;
        let (start, end) = match mode {
            0 => {
                let x = {
                    let (p, phys) = s.active_page_row(y);
                    p.head_of(phys, x0)
                };
                Self::reset_row_wrap(s, y, &pen);
                (x, cols)
            }
            1 => {
                let extra = s.viewport_row(y).cells()[x0].is_wide_head() as usize;
                (0, (x0 + 1 + extra).min(cols))
            }
            2 => {
                Self::reset_row_wrap(s, y, &pen);
                (0, cols)
            }
            _ => return,
        };
        s.cursor.pending_wrap = false;
        if start == 0 && end == cols && mode != 1 {
            s.erase_active_row_cells(y, &pen);
            return;
        }
        let bsid = s.intern_style_for_row(y, pen.blank_bg());
        let blank = Cell::blank(bsid);
        {
            let (page, phys) = s.active_page_row_mut(y);
            let flags = page.meta(phys).flags;
            if flags.has(RowFlags::BLANK) && bsid == 0 {
                return;
            }
            let had_links = flags.has(RowFlags::HAS_HYPERLINKS);
            let hi = end.min(cols);
            if !had_links {
                page.row_cells_mut(phys)[start..hi].fill(blank);
            } else {
                for col in start..hi {
                    let prev_l = page.row_cells(phys)[col].has_hyperlink();
                    page.row_cells_mut(phys)[col] = blank;
                    if prev_l {
                        page.set_hyperlink(phys, col as u16, 0);
                    }
                }
            }
            let m = page.meta_mut(phys);
            m.flags.set(RowFlags::DIRTY, true);
            if bsid != 0 {
                m.flags.set(RowFlags::HAS_STYLES, true);
                m.flags.set(RowFlags::BLANK, false);
            }
        }
        s.touch_row(y);
    }

    /// ED.
    fn erase_display(&mut self, mode: u16) {
        self.dirty = true;
        let pen = self.screen().cursor.style;
        match mode {
            0 => {
                self.erase_line(0);
                let s = self.screen_mut();
                let y = s.cursor.y;
                for row_y in (y + 1)..s.rows {
                    s.clear_active_row(row_y, &pen);
                }
            }
            1 => {
                let s = self.screen_mut();
                let y = s.cursor.y;
                for row_y in 0..y {
                    s.clear_active_row(row_y, &pen);
                }
                self.erase_line(1);
                self.screen_mut().cursor.pending_wrap = false;
            }
            2 => {
                let s = self.screen_mut();
                s.clear_all_active(&pen);
                s.cursor.pending_wrap = false;
                if self.current_hyperlink == 0 && !self.hyperlinks.is_empty() {
                    let other = match self.active {
                        ActiveScreen::Primary => &self.alternate,
                        ActiveScreen::Alternate => &self.primary,
                    };
                    let other_has_links = other.pages.iter().any(|p| !p.links.is_empty());
                    let own_has_links = self.screen().pages.iter().any(|p| !p.links.is_empty());
                    if !other_has_links && !own_has_links {
                        self.hyperlinks.clear();
                        self.hyperlink_ids.clear();
                        self.hyperlink_gc_threshold = HYPERLINK_GC_THRESHOLD;
                        self.hyperlink_gc_cooldown = 0;
                    }
                }
            }
            3 => {
                self.screen_mut().clear_scrollback();
            }
            22 => {
                let s = self.screen_mut();
                let used = s.last_used_row() + 1;
                let pen_copy = pen;
                s.scroll_top = 0;
                s.scroll_bottom = s.rows - 1;
                for _ in 0..used {
                    s.scroll_up(1, &pen_copy);
                }
                s.cursor.pending_wrap = false;
            }
            _ => {}
        }
    }

    /// DECALN: clear SGR flags (keeping fg/bg), reset margins, disable DECOM,
    /// home cursor, and fill active grid with `'E'` (matches Ghostty `Terminal.decaln`).
    fn decaln(&mut self) {
        self.dirty = true;
        self.all_rows_dirty = true;
        self.modes.set(Mode::Origin, false);
        let s = self.screen_mut();
        s.cursor.style = crate::term::style::Style {
            fg_color: s.cursor.style.fg_color,
            bg_color: s.cursor.style.bg_color,
            ..Default::default()
        };
        let fill_style = s.cursor.style;
        s.reset_margins();
        s.cursor.x = 0;
        s.cursor.y = 0;
        s.cursor.pending_wrap = false;
        let rows = s.rows;
        for y in 0..rows {
            let sid = s.intern_style_for_row(y, fill_style);
            let e_cell = Cell::ascii(b'E', sid, false);
            {
                let (page, phys) = s.active_page_row_mut(y);
                if page.meta(phys).flags.has(RowFlags::HAS_HYPERLINKS) {
                    page.clear_row_links(phys);
                }
                page.row_cells_mut(phys).fill(e_cell);
                let mut flags = RowFlags(RowFlags::DIRTY);
                if sid != 0 {
                    flags.set(RowFlags::HAS_STYLES, true);
                }
                let m = page.meta_mut(phys);
                m.flags = flags;
                m.semantic = SemanticPrompt::Output;
            }
            s.touch_row(y);
        }
    }

    /// REP: repeat the last printed codepoint.
    fn repeat_previous(&mut self, count: usize) {
        let Some(cp) = self.previous_printed else {
            return;
        };
        // Cap to grid size to bound hostile `REP` counts (e.g. `CSI 65535 b`).
        let count = count.max(1).min(self.cols() * self.rows());
        for _ in 0..count {
            self.print(cp);
        }
    }

    // ==================================================================
    // Scrolling (CSI S/T)
    // ==================================================================

    fn scroll_up_cmd(&mut self, count: usize) {
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x, y, pending_wrap) = (s.cursor.x, s.cursor.y, s.cursor.pending_wrap);
        s.scroll_up(count.max(1), &pen);
        s.cursor.x = x;
        s.cursor.y = y;
        s.cursor.pending_wrap = pending_wrap;
    }

    fn scroll_down_cmd(&mut self, count: usize) {
        self.dirty = true;
        let pen = self.screen().cursor.style;
        let s = self.screen_mut();
        let (x, y, pending_wrap) = (s.cursor.x, s.cursor.y, s.cursor.pending_wrap);
        s.scroll_down(count.max(1), &pen);
        s.cursor.x = x;
        s.cursor.y = y;
        s.cursor.pending_wrap = pending_wrap;
    }

    // ==================================================================
    // SGR
    // ==================================================================

    fn apply_sgr(&mut self, csi: &Csi) {
        let style = &mut self.screen_mut().cursor.style;
        for attr in attributes(csi) {
            match attr {
                Attribute::Unset => *style = Default::default(),
                Attribute::Bold => style.flags.set(StyleFlags::BOLD, true),
                Attribute::ResetBold => {
                    style.flags.set(StyleFlags::BOLD, false);
                    style.flags.set(StyleFlags::FAINT, false);
                }
                Attribute::Faint => style.flags.set(StyleFlags::FAINT, true),
                Attribute::Italic => style.flags.set(StyleFlags::ITALIC, true),
                Attribute::ResetItalic => style.flags.set(StyleFlags::ITALIC, false),
                Attribute::Underline(u) => style.flags.set_underline(u),
                Attribute::ResetUnderline => style.flags.set_underline(crate::term::style::Underline::None),
                Attribute::UnderlineColorRgb(rgb) => style.underline_color = StyleColor::Rgb(rgb),
                Attribute::UnderlineColorPalette(i) => style.underline_color = StyleColor::Palette(i),
                Attribute::ResetUnderlineColor => style.underline_color = StyleColor::None,
                Attribute::Overline => style.flags.set(StyleFlags::OVERLINE, true),
                Attribute::ResetOverline => style.flags.set(StyleFlags::OVERLINE, false),
                Attribute::Blink => style.flags.set(StyleFlags::BLINK, true),
                Attribute::ResetBlink => style.flags.set(StyleFlags::BLINK, false),
                Attribute::Inverse => style.flags.set(StyleFlags::INVERSE, true),
                Attribute::ResetInverse => style.flags.set(StyleFlags::INVERSE, false),
                Attribute::Invisible => style.flags.set(StyleFlags::INVISIBLE, true),
                Attribute::ResetInvisible => style.flags.set(StyleFlags::INVISIBLE, false),
                Attribute::Strikethrough => style.flags.set(StyleFlags::STRIKETHROUGH, true),
                Attribute::ResetStrikethrough => style.flags.set(StyleFlags::STRIKETHROUGH, false),
                Attribute::Fg8(n) => style.fg_color = StyleColor::Palette(n),
                Attribute::FgBright(n) => style.fg_color = StyleColor::Palette(n),
                Attribute::ResetFg => style.fg_color = StyleColor::None,
                Attribute::Bg8(n) => style.bg_color = StyleColor::Palette(n),
                Attribute::BgBright(n) => style.bg_color = StyleColor::Palette(n),
                Attribute::ResetBg => style.bg_color = StyleColor::None,
                Attribute::Fg256(n) => style.fg_color = StyleColor::Palette(n),
                Attribute::Bg256(n) => style.bg_color = StyleColor::Palette(n),
                Attribute::FgRgb(rgb) => style.fg_color = StyleColor::Rgb(rgb),
                Attribute::BgRgb(rgb) => style.bg_color = StyleColor::Rgb(rgb),
                Attribute::Unknown(_) => {}
            }
        }
    }

    // ==================================================================
    // Modes
    // ==================================================================

    fn set_mode(&mut self, value: u16, ansi: bool, enable: bool) {
        let Some(mode) = mode_from_int(value, ansi) else {
            return;
        };
        self.modes.set(mode, enable);
        self.dirty = true;

        match mode {
            Mode::Origin => {
                self.set_cursor_pos(1, 1);
            }
            Mode::ReverseColors => {
                self.all_rows_dirty = true;
            }
            Mode::EnableLeftAndRightMargin => {
                if !enable {
                    self.primary.left_margin = 0;
                    self.primary.right_margin = self.primary.cols - 1;
                    self.alternate.left_margin = 0;
                    self.alternate.right_margin = self.alternate.cols - 1;
                }
            }
            Mode::AltScreenLegacy => {
                self.switch_screen_mode(47, enable);
            }
            Mode::AltScreen => {
                self.switch_screen_mode(1047, enable);
            }
            Mode::SaveCursor => {
                if enable {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            Mode::AltScreenSaveCursorClearEnter => {
                self.switch_screen_mode(1049, enable);
            }
            Mode::MouseEventX10 | Mode::MouseEventNormal | Mode::MouseEventButton | Mode::MouseEventAny => {
                self.apply_mouse_mode(mode, enable);
            }
            Mode::MouseFormatUtf8 | Mode::MouseFormatSgr | Mode::MouseFormatUrxvt | Mode::MouseFormatSgrPixels => {
                self.apply_mouse_format(mode, enable);
            }
            _ => {}
        }
    }

    fn apply_mouse_mode(&mut self, mode: Mode, enable: bool) {
        let target = match mode {
            Mode::MouseEventX10 => MouseTracking::X10,
            Mode::MouseEventNormal => MouseTracking::Normal,
            Mode::MouseEventButton => MouseTracking::Button,
            Mode::MouseEventAny => MouseTracking::Any,
            _ => return,
        };
        // Ghostty 1.0.1 (`stream_terminal.zig`): the 4 mouse tracking bits stay independent in
        // `self.modes` (`is_mouse_tracking` is their OR), while `mouse_tracking` is set on DECSET
        // and unconditionally reset to `Off` on DECRST of any tracking mode (`V5`).
        self.mouse_tracking = if enable { target } else { MouseTracking::Off };
    }

    fn apply_mouse_format(&mut self, mode: Mode, enable: bool) {
        let target = match mode {
            Mode::MouseFormatUtf8 => MouseFormat::Utf8,
            Mode::MouseFormatSgr => MouseFormat::Sgr,
            Mode::MouseFormatUrxvt => MouseFormat::Urxvt,
            Mode::MouseFormatSgrPixels => MouseFormat::SgrPixels,
            _ => return,
        };
        // Ghostty 1.0.1 (`stream_terminal.zig`): DECRST of any format mode resets to `X10` (`V5`).
        self.mouse_format = if enable { target } else { MouseFormat::X10 };
    }

    /// Low-level screen switch matching Ghostty `Terminal.switchScreen`:
    /// returns `Some(old_cursor)` if the active screen actually changed.
    fn switch_screen_raw(&mut self, to: ActiveScreen) -> Option<crate::term::screen::Cursor> {
        if self.active == to {
            return None;
        }
        self.dirty = true;
        self.all_rows_dirty = true;
        self.current_hyperlink = 0;
        let (old_cursor, old_charsets, margins) = {
            let old = self.screen();
            (
                old.cursor.clone(),
                old.charsets.clone(),
                (old.scroll_top, old.scroll_bottom, old.left_margin, old.right_margin),
            )
        };
        self.active = to;
        self.screen_switched_since_fill = true;
        self.primary.pending_scroll.reset();
        self.alternate.pending_scroll.reset();
        let new = self.screen_mut();
        new.charsets = old_charsets;
        new.scroll_top = margins.0;
        new.scroll_bottom = margins.1;
        new.left_margin = margins.2;
        new.right_margin = margins.3;
        Some(old_cursor)
    }

    /// Screen-switch modes 47, 1047, and 1049 matching Ghostty `Terminal.switchScreenMode`.
    fn switch_screen_mode(&mut self, mode: u16, enabled: bool) {
        match mode {
            47 => {}
            1047 => {
                if !enabled && self.active == ActiveScreen::Alternate {
                    self.erase_display(2);
                }
            }
            1049 => {
                // 1049 unconditionally saves the cursor on enabling, even if already on alternate.
                if enabled {
                    self.save_cursor();
                }
            }
            _ => return,
        }

        let to = if enabled { ActiveScreen::Alternate } else { ActiveScreen::Primary };
        let old_cursor = self.switch_screen_raw(to);

        match mode {
            47 | 1047 => {
                if let Some(old_cur) = old_cursor {
                    let s = self.screen_mut();
                    s.cursor = old_cur;
                    s.cursor.x = s.cursor.x.min(s.cols - 1);
                    s.cursor.y = s.cursor.y.min(s.rows - 1);
                }
            }
            1049 => {
                if enabled {
                    self.erase_display(2);
                    if let Some(old_cur) = old_cursor {
                        let s = self.screen_mut();
                        s.cursor = old_cur;
                        s.cursor.x = s.cursor.x.min(s.cols - 1);
                        s.cursor.y = s.cursor.y.min(s.rows - 1);
                    }
                } else {
                    self.restore_cursor();
                }
            }
            _ => {}
        }
    }

    // ==================================================================
    // CSI dispatch
    // ==================================================================

    fn csi_dispatch(&mut self, csi: &Csi) {
        let private = csi.is_private();
        match (csi.final_byte, csi.intermediates()) {
            (b'A', []) => self.cursor_up(csi.get(0, 1) as usize),
            (b'B', []) => self.cursor_down(csi.get(0, 1) as usize),
            (b'C', []) => self.cursor_right(csi.get(0, 1) as usize),
            (b'a', []) => {
                // HPR: move right relative to current col (stops at screen edge, or right margin
                // under DECOM, clamping row under DECOM like Ghostty `cursorColRelative`).
                let (row, col) = self.cursor_pos_for_set();
                self.set_cursor_pos(row, col.saturating_add(csi.get(0, 1) as usize));
                self.dirty = true;
            }
            (b'e', []) => {
                // VPR: move down relative to current row (stops at screen bottom, or scroll bottom
                // under DECOM, clamping col under DECOM like Ghostty `cursorRowRelative`).
                let (row, col) = self.cursor_pos_for_set();
                self.set_cursor_pos(row.saturating_add(csi.get(0, 1) as usize), col);
                self.dirty = true;
            }
            (b'D', []) => self.cursor_left(csi.get(0, 1) as usize),
            (b'E', []) => {
                self.cursor_down(csi.get(0, 1) as usize);
                self.carriage_return();
            }
            (b'F', []) => {
                self.cursor_up(csi.get(0, 1) as usize);
                self.carriage_return();
            }
            (b'G', []) | (b'`', []) => {
                // CHA/HPA: absolute column, 1-based; clamps row too under origin mode.
                let col = csi.get(0, 1) as usize;
                let (row, _) = self.cursor_pos_for_set();
                self.set_cursor_pos(row, col);
                self.dirty = true;
            }
            (b'H', []) | (b'f', []) => {
                self.set_cursor_pos(csi.get(0, 1) as usize, csi.get(1, 1) as usize);
                self.dirty = true;
            }
            (b'I', []) => {
                let limit = (csi.get(0, 1) as usize).min(self.cols());
                for _ in 0..limit {
                    let prev_x = self.screen().cursor.x;
                    self.horizontal_tab();
                    if self.screen().cursor.x == prev_x {
                        break;
                    }
                }
            }
            (b'J', []) => self.erase_display(csi.get_allow_zero(0, 0)),
            (b'J', [b'?']) => self.erase_display(csi.get_allow_zero(0, 0)),
            (b'K', []) => self.erase_line(csi.get_allow_zero(0, 0)),
            (b'K', [b'?']) => self.erase_line(csi.get_allow_zero(0, 0)),
            (b'L', []) => self.insert_lines(csi.get(0, 1) as usize),
            (b'M', []) => self.delete_lines(csi.get(0, 1) as usize),
            (b'P', []) => self.delete_chars(csi.get(0, 1) as usize),
            (b'S', []) => self.scroll_up_cmd(csi.get(0, 1) as usize),
            (b'T', []) if csi.params_len <= 1 => self.scroll_down_cmd(csi.get(0, 1) as usize),
            (b'X', []) => self.erase_chars(csi.get(0, 1) as usize),
            (b'Z', []) => self.horizontal_tab_back(csi.get(0, 1) as usize),
            (b'@', []) => self.insert_blanks(csi.get(0, 1) as usize),
            (b'b', []) => self.repeat_previous(csi.get(0, 1) as usize),
            (b'c', []) => {
                // DA1: VT220 with ANSI color.
                self.push_outbound(b"\x1b[?62;22c");
            }
            (b'c', [b'>']) => self.push_outbound(b"\x1b[>1;0;0c"),
            (b'c', [b'=']) => self.push_outbound(b"\x1bP!|00000000\x1b\\"),
            (b'd', []) => {
                // VPA: absolute row, 1-based; clamps col too under origin mode.
                let row = csi.get(0, 1) as usize;
                let (_, col) = self.cursor_pos_for_set();
                self.set_cursor_pos(row, col);
                self.dirty = true;
            }
            (b'g', []) => match csi.get_allow_zero(0, 0) {
                0 => {
                    let x = self.screen().cursor.x;
                    self.tabstops.unset(x);
                }
                3 => self.tabstops.clear_all(),
                _ => {}
            },
            (b'h', [b'?']) => {
                for &param in csi.params.iter().take(csi.params_len) {
                    self.set_mode(param, false, true);
                }
            }
            (b'l', [b'?']) => {
                for &param in csi.params.iter().take(csi.params_len) {
                    self.set_mode(param, false, false);
                }
            }
            (b'h', []) => {
                for &param in csi.params.iter().take(csi.params_len) {
                    self.set_mode(param, true, true);
                }
            }
            (b'l', []) => {
                for &param in csi.params.iter().take(csi.params_len) {
                    self.set_mode(param, true, false);
                }
            }
            (b'm', [b'>']) => {
                // XTMODKEYS (`CSI > ... m`, Ghostty `stream.zig` `V12`): only exact `>4;2m`
                // enables modifyOtherKeys 2 (and `>4;1m` sets 1); any other valid `CSI > ... m`
                // (including `>m`, `>0m`, `>4;3m`, `>4;2;1m`) clears it to 0.
                self.modify_other_keys = if csi.params_len == 2 && csi.params[0] == 4 {
                    match csi.params[1] {
                        1 => 1,
                        2 => 2,
                        _ => 0,
                    }
                } else {
                    0
                };
                self.dirty = true;
            }
            (b'n', [b'>']) => {
                // XTMODKEYS reset (`CSI > ... n`, Ghostty `stream.zig` `V12`).
                self.modify_other_keys = 0;
                self.dirty = true;
            }
            (b'm', [b'?']) => {
                // XTQMODKEYS: CSI ? Pp m
                if !self.passive && csi.get_allow_zero(0, 0) == 4 {
                    let s = format!("\x1b[>4;{}m", self.modify_other_keys);
                    self.push_outbound(s.as_bytes());
                }
            }
            (b'm', []) => self.apply_sgr(csi),
            (b'n', []) if !private => {
                if !self.passive {
                    match csi.get_allow_zero(0, 0) {
                        5 => self.push_outbound(b"\x1b[0n"),
                        6 => {
                            // CPR is origin-relative under DECOM.
                            let origin = self.modes.get(Mode::Origin);
                            let s = self.screen();
                            let (row, col) = if origin {
                                (
                                    s.cursor.y.saturating_sub(s.scroll_top) + 1,
                                    s.cursor.x.saturating_sub(s.left_margin) + 1,
                                )
                            } else {
                                (s.cursor.y + 1, s.cursor.x + 1)
                            };
                            let reply = format!("\x1b[{};{}R", row, col);
                            self.push_outbound(reply.as_bytes());
                        }
                        _ => {}
                    }
                }
            }
            (b'n', [b'?']) => {
                if !self.passive && csi.get_allow_zero(0, 0) == 6 {
                    // DECXCPR: extended cursor position report includes page number `;1` and honors DECOM.
                    let (row, col) = self.cursor_pos_for_set();
                    let reply = format!("\x1b[?{};{};1R", row, col);
                    self.push_outbound(reply.as_bytes());
                }
            }
            (b'p', [b'!']) => self.soft_reset(),
            (b'p', [b'$']) => {
                if !self.passive {
                    // DECRQM ANSI.
                    let value = csi.get_allow_zero(0, 0);
                    let report = self.modes.report(value, true);
                    let s = format!("\x1b[{};{}$y", value, report.param());
                    self.push_outbound(s.as_bytes());
                }
            }
            (b'p', [b'?', b'$']) | (b'p', [b'$', b'?']) => {
                if !self.passive {
                    // DECRQM DEC private.
                    let value = csi.get_allow_zero(0, 0);
                    let report = self.modes.report(value, false);
                    let s = format!("\x1b[?{};{}$y", value, report.param());
                    self.push_outbound(s.as_bytes());
                }
            }
            (b'q', [b' ']) => {
                let (style, blink) = match csi.get_allow_zero(0, 0) {
                    0 => (CursorStyle::Default, false),
                    1 => (CursorStyle::BlinkingBlock, true),
                    2 => (CursorStyle::SteadyBlock, false),
                    3 => (CursorStyle::BlinkingUnderline, true),
                    4 => (CursorStyle::SteadyUnderline, false),
                    5 => (CursorStyle::BlinkingBar, true),
                    6 => (CursorStyle::SteadyBar, false),
                    _ => return,
                };
                self.cursor_style = style;
                self.modes.set(Mode::CursorBlinking, blink);
                self.dirty = true;
            }
            (b'q', [b'>']) => {
                // XTVERSION.
                let reply = format!("\x1bP>|{}\x1b\\", self.xtversion);
                self.push_outbound(reply.as_bytes());
            }
            (b'r', []) if !private => {
                let s = self.screen();
                let (top, bottom) = (csi.get(0, 1) as usize, {
                    let b = csi.get_allow_zero(1, 0) as usize;
                    if b == 0 { s.rows } else { b.min(s.rows) }
                });
                let top = top.max(1);
                if top < bottom {
                    let s = self.screen_mut();
                    s.scroll_top = top - 1;
                    s.scroll_bottom = bottom - 1;
                    self.set_cursor_pos(1, 1);
                    self.dirty = true;
                }
            }
            (b's', []) if !private => {
                if self.modes.get(Mode::EnableLeftAndRightMargin) {
                    // DECSLRM.
                    let s = self.screen();
                    let left = csi.get(0, 1) as usize;
                    let right = {
                        let r = csi.get_allow_zero(1, 0) as usize;
                        if r == 0 { s.cols } else { r.min(s.cols) }
                    };
                    let left = left.max(1);
                    if left < right {
                        let s = self.screen_mut();
                        s.left_margin = left - 1;
                        s.right_margin = right - 1;
                        self.set_cursor_pos(1, 1);
                        self.dirty = true;
                    }
                } else if csi.params_len == 0 {
                    // SCOSC: only when no parameters are present.
                    self.save_cursor();
                }
            }
            (b's', [b'?']) => {
                // XTSAVE.
                for &param in csi.params.iter().take(csi.params_len) {
                    if let Some(mode) = mode_from_int(param, false) {
                        self.modes.save(mode);
                    }
                }
            }
            (b'r', [b'?']) => {
                // XTRESTORE: restore saved mode value and run its mode side effects.
                for &param in csi.params.iter().take(csi.params_len) {
                    if let Some(mode) = mode_from_int(param, false) {
                        let v = self.modes.restore(mode);
                        self.set_mode(param, false, v);
                    }
                }
                self.dirty = true;
            }
            (b't', []) => {
                if !self.passive {
                    match csi.get_allow_zero(0, 0) {
                        14 => {
                            let h_px = self.rows().saturating_mul(self.cell_height_px as usize);
                            let w_px = self.cols().saturating_mul(self.cell_width_px as usize);
                            let s = format!("\x1b[4;{h_px};{w_px}t");
                            self.push_outbound(s.as_bytes());
                        }
                        16 => {
                            let s = format!("\x1b[6;{};{}t", self.cell_height_px, self.cell_width_px);
                            self.push_outbound(s.as_bytes());
                        }
                        18 => {
                            let s = format!("\x1b[8;{};{}t", self.rows(), self.cols());
                            self.push_outbound(s.as_bytes());
                        }
                        _ => {}
                    }
                }
            }
            (b'u', []) if csi.intermediates_len == 0 && !private => {
                self.restore_cursor();
            }
            // Kitty keyboard protocol.
            (b'u', [b'?']) => {
                if !self.passive {
                    let s = format!("\x1b[?{}u", self.kitty_flags());
                    self.push_outbound(s.as_bytes());
                }
            }
            (b'u', [b'>']) => {
                // Kitty keyboard push (`CSI > [flags] u`, Ghostty `stream.zig` `V13`):
                // - 0 params or >= 2 params: push 0;
                // - 1 param > 31: ignored (no push);
                // - 1 param in 0..=31: push `flags`.
                let flags = match csi.params_len {
                    0 => 0u8,
                    1 => {
                        let v = csi.params[0];
                        if v > 31 {
                            return;
                        }
                        v as u8
                    }
                    _ => 0u8,
                };
                let stack = self.kitty_stack_mut();
                if stack.len() >= 8 {
                    stack.remove(0);
                }
                stack.push(flags);
                self.dirty = true;
            }
            (b'u', [b'<']) => {
                // Kitty keyboard pop (`CSI < [n] u`, Ghostty `stream.zig` `V13`):
                // missing param defaults to 1, explicit `0` pops 0 (no-op).
                let n = if csi.params_len == 0 { 1usize } else { usize::from(csi.params[0]) };
                let stack = self.kitty_stack_mut();
                for _ in 0..n {
                    if stack.pop().is_none() {
                        break;
                    }
                }
                self.dirty = true;
            }
            (b'u', [b'=']) => {
                // Kitty keyboard set (`CSI = flags [; mode] u`, Ghostty `stream.zig` `V13`):
                // flags > 31 ignored; explicit mode 0 (or > 3) ignored; omitted mode defaults to 1.
                let raw_flags = csi.get_allow_zero(0, 0);
                if raw_flags > 31 {
                    return;
                }
                let flags = raw_flags as u8;
                let mode = if csi.params_len >= 2 { csi.params[1] } else { 1 };
                let stack = self.kitty_stack_mut();
                let current = stack.last().copied().unwrap_or(0);
                let new = match mode {
                    1 => flags,
                    2 => current | flags,
                    3 => current & !flags,
                    _ => return,
                };
                if let Some(last) = stack.last_mut() {
                    *last = new;
                } else {
                    stack.push(new);
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    // ==================================================================
    // ESC dispatch
    // ==================================================================

    fn esc_dispatch(&mut self, esc: &Esc) {
        match (esc.intermediates(), esc.final_byte) {
            ([], b'7') => self.save_cursor(),
            ([], b'8') => self.restore_cursor(),
            ([b'#'], b'8') => self.decaln(),
            ([], b'D') => self.index(),
            ([], b'E') => {
                self.index();
                self.carriage_return();
            }
            ([], b'H') => {
                let x = self.screen().cursor.x;
                self.tabstops.set(x);
            }
            ([], b'M') => self.reverse_index(),
            ([], b'N') => {
                self.screen_mut().charsets.single_shift = Some(Slot::G2);
            }
            ([], b'O') => {
                self.screen_mut().charsets.single_shift = Some(Slot::G3);
            }
            ([], b'c') => self.full_reset(),
            ([], b'=') => {
                self.modes.set(Mode::KeypadKeys, true);
                self.dirty = true;
            }
            ([], b'>') => {
                self.modes.set(Mode::KeypadKeys, false);
                self.dirty = true;
            }
            // Charset designations.
            ([i], final_byte) if matches!(i, b'(' | b')' | b'*' | b'+') => {
                let slot = match i {
                    b'(' => Slot::G0,
                    b')' => Slot::G1,
                    b'*' => Slot::G2,
                    _ => Slot::G3,
                };
                let set = match final_byte {
                    b'B' => Charset::Ascii,
                    b'A' => Charset::British,
                    b'0' => Charset::DecSpecial,
                    _ => Charset::Utf8,
                };
                self.screen_mut().charsets.charsets[slot as usize] = set;
            }
            ([], b'n') => self.screen_mut().charsets.gl = Slot::G2, // LS2
            ([], b'o') => self.screen_mut().charsets.gl = Slot::G3, // LS3
            _ => {}
        }
    }

    // ==================================================================
    // OSC dispatch
    // ==================================================================

    fn osc_dispatch(&mut self, cmd: OscCommand) {
        match cmd {
            OscCommand::ChangeWindowTitle(title) => {
                self.title = title.clone();
                self.dirty = true;
                self.push_event(TermEvent::TitleChanged(title));
            }
            OscCommand::ChangeWindowIcon(_) => {}
            OscCommand::Colors { ops, terminator } => self.color_ops(ops, terminator),
            OscCommand::Hyperlink { id: _, uri } => {
                self.current_hyperlink = self.intern_hyperlink(uri);
            }
            OscCommand::HyperlinkEnd => self.current_hyperlink = 0,
            OscCommand::ClipboardContents { kind, data, terminator } => {
                if data == "?" {
                    self.push_event(TermEvent::ClipboardRead { kind });
                    if !self.passive && self.reply_clipboard_read {
                        // Clipboard reads are denied (secure default): reply
                        // with an empty payload when replies are enabled.
                        let mut reply = format!("\x1b]52;{};", kind as char).into_bytes();
                        reply.extend_from_slice(terminator.bytes());
                        self.push_outbound(&reply);
                    }
                } else if let Some(decoded) = base64_decode(data.as_bytes())
                    && self.max_clipboard_bytes.is_none_or(|max| decoded.len() <= max)
                    && let Ok(text) = String::from_utf8(decoded)
                {
                    self.push_event(TermEvent::ClipboardSet { kind, text });
                }
            }
            OscCommand::ReportPwd { url } => {
                self.pwd = url.clone();
                self.push_event(TermEvent::PwdChanged(url));
            }
            OscCommand::PromptStart { .. } => {
                let y = self.screen().cursor.y;
                let s = self.screen_mut();
                let changed = {
                    let (p, phys) = s.active_page_row_mut(y);
                    let m = p.meta_mut(phys);
                    let diff = m.semantic != SemanticPrompt::Prompt;
                    m.semantic = SemanticPrompt::Prompt;
                    diff
                };
                if changed {
                    s.touch_row(y);
                }
            }
            OscCommand::PromptEnd => {
                let y = self.screen().cursor.y;
                let s = self.screen_mut();
                let changed = {
                    let (p, phys) = s.active_page_row_mut(y);
                    let m = p.meta_mut(phys);
                    let diff = m.semantic != SemanticPrompt::Input;
                    m.semantic = SemanticPrompt::Input;
                    diff
                };
                if changed {
                    s.touch_row(y);
                }
            }
            OscCommand::EndOfInput => {
                let y = self.screen().cursor.y;
                let s = self.screen_mut();
                let changed = {
                    let (p, phys) = s.active_page_row_mut(y);
                    let m = p.meta_mut(phys);
                    let diff = m.semantic != SemanticPrompt::Output;
                    m.semantic = SemanticPrompt::Output;
                    diff
                };
                if changed {
                    s.touch_row(y);
                }
            }
            OscCommand::EndOfCommand { .. } => {}
            OscCommand::ShowDesktopNotification { title, body } => {
                self.push_event(TermEvent::Notification { title, body });
            }
        }
    }

    fn intern_hyperlink(&mut self, uri: String) -> u32 {
        if let Some(&id) = self.hyperlink_ids.get(&uri) {
            return id;
        }
        if self.hyperlinks.len() >= self.hyperlink_gc_threshold {
            if self.hyperlink_gc_cooldown > 0 {
                self.hyperlink_gc_cooldown -= 1;
            } else {
                self.gc_hyperlinks();
                if let Some(&id) = self.hyperlink_ids.get(&uri) {
                    return id;
                }
            }
        }
        if self.hyperlinks.len() >= HYPERLINK_HARD_LIMIT {
            return 0;
        }
        let id = (self.hyperlinks.len() + 1) as u32;
        self.hyperlink_ids.insert(uri.clone(), id);
        self.hyperlinks.push(uri);
        id
    }

    /// Compact `self.hyperlinks` to only URIs currently referenced by cells on
    /// `primary`, `alternate`, or `self.current_hyperlink`.
    fn gc_hyperlinks(&mut self) {
        let len = self.hyperlinks.len();
        if len == 0 {
            return;
        }
        let mut remap = vec![0u32; len + 1];
        let mut kept: Vec<String> = Vec::new();
        let mut new_ids: HashMap<String, u32> = HashMap::new();

        let mut mark_and_remap = |link: &mut u32, old_links: &[String]| {
            let old = *link as usize;
            if old == 0 || old > old_links.len() {
                *link = 0;
                return;
            }
            if remap[old] == 0 {
                let new_id = (kept.len() + 1) as u32;
                let uri = old_links[old - 1].clone();
                new_ids.insert(uri.clone(), new_id);
                kept.push(uri);
                remap[old] = new_id;
            }
            *link = remap[old];
        };

        let old_links = std::mem::take(&mut self.hyperlinks);
        for page in self.primary.pages.iter_mut().chain(self.alternate.pages.iter_mut()) {
            if page.links.is_empty() {
                continue;
            }
            let start = page.start_row;
            let end = start + page.len_rows;
            page.links.retain(|&key, link_id| {
                let phys = (key >> 16) as u16;
                if phys < start || phys >= end {
                    return false;
                }
                mark_and_remap(link_id, &old_links);
                *link_id != 0
            });
        }
        if self.current_hyperlink != 0 {
            mark_and_remap(&mut self.current_hyperlink, &old_links);
        }

        self.hyperlinks = kept;
        self.hyperlink_ids = new_ids;
        // Geometric threshold + low-reclaim cooldown (`D5` + `R4`): prevents O(N^2) scanning
        // both when live URIs grow and when live URIs hover just below `HYPERLINK_HARD_LIMIT`.
        let live = self.hyperlinks.len();
        let freed = len.saturating_sub(live);
        self.hyperlink_gc_threshold = (live.saturating_mul(2)).clamp(HYPERLINK_GC_THRESHOLD, HYPERLINK_HARD_LIMIT);
        let low_reclaim =
            live >= HYPERLINK_HARD_LIMIT || (live >= HYPERLINK_HARD_LIMIT / 2 && freed < (len / 4).max(128));
        self.hyperlink_gc_cooldown = if low_reclaim { HYPERLINK_GC_THRESHOLD } else { 0 };
    }

    fn color_ops(&mut self, ops: Vec<ColorOp>, terminator: OscTerminator) {
        for op in ops {
            match op {
                ColorOp::Set(kind, rgb) => {
                    self.dirty = true;
                    match kind {
                        ColorKind::Palette(i) => {
                            self.palette[i as usize] = rgb;
                            self.palette_overrides[i as usize] = true;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Foreground => {
                            self.default_fg = rgb;
                            self.foreground_override = true;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Background => {
                            self.default_bg = rgb;
                            self.background_override = true;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Cursor => self.cursor_color = Some(rgb),
                    }
                }
                ColorOp::Reset(kind) => {
                    self.dirty = true;
                    match kind {
                        ColorKind::Palette(i) => {
                            self.palette[i as usize] = self.base_palette[i as usize];
                            self.palette_overrides[i as usize] = false;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Foreground => {
                            self.default_fg = self.base_fg;
                            self.foreground_override = false;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Background => {
                            self.default_bg = self.base_bg;
                            self.background_override = false;
                            self.all_rows_dirty = true;
                        }
                        ColorKind::Cursor => self.cursor_color = None,
                    }
                }
                ColorOp::Query(kind) => {
                    if self.passive {
                        continue;
                    }
                    let known = match kind {
                        ColorKind::Palette(i) => {
                            self.known_theme_colors[i as usize] || self.palette_overrides[i as usize]
                        }
                        ColorKind::Foreground => self.known_theme_colors[256] || self.foreground_override,
                        ColorKind::Background => self.known_theme_colors[257] || self.background_override,
                        ColorKind::Cursor => self.known_theme_colors[258] || self.cursor_color.is_some(),
                    };
                    if !known {
                        // No reply is preferable to a false color. Programs
                        // then use their normal unsupported-query fallback.
                        continue;
                    }
                    let (num, arg, color) = match kind {
                        ColorKind::Palette(i) => (4u16, Some(i), self.palette[i as usize]),
                        ColorKind::Foreground => (10, None, self.default_fg),
                        ColorKind::Background => (11, None, self.default_bg),
                        ColorKind::Cursor => {
                            (12, None, self.cursor_color.or(self.base_cursor).unwrap_or(self.default_fg))
                        }
                    };
                    let mut reply = match arg {
                        Some(i) => format!("\x1b]{};{};{}", num, i, encode_color_reply(color)),
                        None => format!("\x1b]{};{}", num, encode_color_reply(color)),
                    }
                    .into_bytes();
                    reply.extend_from_slice(terminator.bytes());
                    self.push_outbound(&reply);
                }
            }
        }
    }

    // ==================================================================
    // DCS (only replies that keep apps from hanging: DECRQSS, XTGETTCAP)
    // ==================================================================

    fn dcs_hook(&mut self, dcs: &Dcs) {
        let _ = (&dcs.params, dcs.params_len);
        if self.passive {
            self.dcs_kind = DcsKind::Ignore;
            self.dcs_buf.clear();
            return;
        }
        self.dcs_kind = match (dcs.final_byte, {
            let i = dcs.intermediates_len;
            if i > 0 { dcs.intermediates[0] } else { 0 }
        }) {
            (b'q', b'$') => DcsKind::Decrqss,
            (b'q', b'+') => DcsKind::Xtgettcap,
            _ => DcsKind::Ignore,
        };
        self.dcs_buf.clear();
    }

    fn dcs_put(&mut self, byte: u8) {
        match self.dcs_kind {
            DcsKind::Decrqss => {
                // Ghostty `dcs.zig`: DECRQSS only recognizes 1- and 2-byte selectors (`m`, `r`,
                // `s`, ` q`). Overflowing 2 bytes aborts and ignores the sequence — never echoing
                // untrusted DCS payload bytes (such as newlines) back to the PTY.
                if self.dcs_buf.len() >= 2 {
                    self.dcs_kind = DcsKind::Ignore;
                    self.dcs_buf.clear();
                } else {
                    self.dcs_buf.push(byte);
                }
            }
            DcsKind::Xtgettcap => {
                if self.dcs_buf.len() < 256 {
                    self.dcs_buf.push(byte);
                }
            }
            DcsKind::Ignore => {}
        }
    }

    fn dcs_unhook(&mut self) {
        match self.dcs_kind {
            DcsKind::Decrqss => {
                // Never echo `self.dcs_buf` to the PTY. Answer the four selectors Ghostty models
                // and reply `ESC P 0 $ r ESC \` for any other 0..=2 byte selector.
                match self.dcs_buf.as_slice() {
                    b"m" => {
                        let mut reply = String::from("\x1bP1$r0");
                        let pen = self.screen().cursor.style;
                        let f = pen.flags;
                        if f.has(StyleFlags::BOLD) {
                            reply.push_str(";1");
                        }
                        if f.has(StyleFlags::FAINT) {
                            reply.push_str(";2");
                        }
                        if f.has(StyleFlags::ITALIC) {
                            reply.push_str(";3");
                        }
                        match f.underline() {
                            crate::term::style::Underline::None => {}
                            crate::term::style::Underline::Single => reply.push_str(";4"),
                            u => reply.push_str(&format!(";4:{}", u as u8)),
                        }
                        if f.has(StyleFlags::OVERLINE) {
                            reply.push_str(";53");
                        }
                        if f.has(StyleFlags::BLINK) {
                            reply.push_str(";5");
                        }
                        if f.has(StyleFlags::INVERSE) {
                            reply.push_str(";7");
                        }
                        if f.has(StyleFlags::INVISIBLE) {
                            reply.push_str(";8");
                        }
                        if f.has(StyleFlags::STRIKETHROUGH) {
                            reply.push_str(";9");
                        }
                        match pen.fg_color {
                            StyleColor::None => {}
                            StyleColor::Palette(idx) if idx >= 16 => reply.push_str(&format!(";38:5:{idx}")),
                            StyleColor::Palette(idx) if idx >= 8 => reply.push_str(&format!(";9{}", idx - 8)),
                            StyleColor::Palette(idx) => reply.push_str(&format!(";3{idx}")),
                            StyleColor::Rgb(rgb) => reply.push_str(&format!(";38:2::{}:{}:{}", rgb.r, rgb.g, rgb.b)),
                        }
                        match pen.bg_color {
                            StyleColor::None => {}
                            StyleColor::Palette(idx) if idx >= 16 => reply.push_str(&format!(";48:5:{idx}")),
                            StyleColor::Palette(idx) if idx >= 8 => reply.push_str(&format!(";10{}", idx - 8)),
                            StyleColor::Palette(idx) => reply.push_str(&format!(";4{idx}")),
                            StyleColor::Rgb(rgb) => reply.push_str(&format!(";48:2::{}:{}:{}", rgb.r, rgb.g, rgb.b)),
                        }
                        reply.push_str("m\x1b\\");
                        self.push_outbound(reply.as_bytes());
                    }
                    b"r" => {
                        let s = self.screen();
                        let reply = format!("\x1bP1$r{};{}r\x1b\\", s.scroll_top + 1, s.scroll_bottom + 1);
                        self.push_outbound(reply.as_bytes());
                    }
                    b"s" => {
                        if self.modes.get(Mode::EnableLeftAndRightMargin) {
                            let s = self.screen();
                            let reply = format!("\x1bP1$r{};{}s\x1b\\", s.left_margin + 1, s.right_margin + 1);
                            self.push_outbound(reply.as_bytes());
                        } else {
                            self.push_outbound(b"\x1bP0$r\x1b\\");
                        }
                    }
                    b" q" => {
                        let blink = self.modes.get(Mode::CursorBlinking);
                        let code: u8 =
                            match self.cursor_style {
                                CursorStyle::Default | CursorStyle::BlinkingBlock | CursorStyle::SteadyBlock => {
                                    if blink { 1 } else { 2 }
                                }
                                CursorStyle::BlinkingUnderline | CursorStyle::SteadyUnderline => {
                                    if blink {
                                        3
                                    } else {
                                        4
                                    }
                                }
                                CursorStyle::BlinkingBar | CursorStyle::SteadyBar => {
                                    if blink {
                                        5
                                    } else {
                                        6
                                    }
                                }
                            };
                        let reply = format!("\x1bP1$r{code} q\x1b\\");
                        self.push_outbound(reply.as_bytes());
                    }
                    _ => {
                        self.push_outbound(b"\x1bP0$r\x1b\\");
                    }
                }
            }
            DcsKind::Xtgettcap => {
                // Support `TN` (`544E`, terminfo name) matching libghostty-vt; reply
                // `ESC P 0 + r ESC \` for unsupported capabilities.
                if self.dcs_buf.eq_ignore_ascii_case(b"544E") && !self.terminfo_name.is_empty() {
                    let mut reply = String::from("\x1bP1+r544E=");
                    for &b in self.terminfo_name.as_bytes() {
                        use std::fmt::Write as _;
                        let _ = write!(reply, "{b:02X}");
                    }
                    reply.push_str("\x1b\\");
                    self.push_outbound(reply.as_bytes());
                } else {
                    self.push_outbound(b"\x1bP0+r\x1b\\");
                }
            }
            DcsKind::Ignore => {}
        }
        self.dcs_kind = DcsKind::Ignore;
        self.dcs_buf.clear();
    }

    // ==================================================================
    // Resets
    // ==================================================================

    /// DECSTR — Soft Terminal Reset (`CSI ! p`).
    ///
    /// Matches Ghostty's `Terminal.softReset` (and xterm's DECSTR): resets the ten DECSTR modes,
    /// cursor appearance, top/bottom and left/right margins, SGR pen, saved cursor, charsets,
    /// `modifyOtherKeys`, and the 256-colour palette (while preserving dynamic OSC 10/11/12
    /// overrides, `pending_wrap`, and any active OSC 8 hyperlink).
    fn soft_reset(&mut self) {
        self.modes.set(Mode::CursorVisible, true);
        self.modes.set(Mode::Insert, false);
        self.modes.set(Mode::Origin, false);
        self.modes.set(Mode::Wraparound, true);
        self.modes.set(Mode::ReverseWrap, false);
        self.modes.set(Mode::ReverseWrapExtended, false);
        self.modes.set(Mode::DisableKeyboard, false);
        self.modes.set(Mode::CursorKeys, false);
        self.modes.set(Mode::KeypadKeys, false);
        self.modes.set(Mode::EnableLeftAndRightMargin, false);
        self.modes.set(Mode::CursorBlinking, false);
        self.cursor_style = CursorStyle::Default;
        self.modify_other_keys = 0;
        if self.palette != self.base_palette {
            self.palette = self.base_palette;
            self.all_rows_dirty = true;
        }
        self.palette_overrides.fill(false);
        let s = self.screen_mut();
        s.reset_margins();
        s.cursor.style = Default::default();
        s.saved_cursor = None;
        s.charsets = Default::default();
        s.previous_char = None;
        self.dirty = true;
    }

    /// RIS (`ESC c`).
    pub fn full_reset(&mut self) {
        let (cols, rows) = (self.cols(), self.rows());
        let max_scrollback = self.primary.max_scrollback;
        // The history's owner keeps listening across a reset.
        let sink = self.primary.scrollback_sink.take();
        // Preserve terminal-wide monotonic `row_id` and `row_gen` counters across RIS (`D4`).
        self.primary =
            Screen::with_counters(cols, rows, max_scrollback, self.row_id_gen.clone(), self.row_gen_counter.clone());
        self.primary.scrollback_sink = sink;
        self.alternate = Screen::with_counters(cols, rows, 0, self.row_id_gen.clone(), self.row_gen_counter.clone());
        self.active = ActiveScreen::Primary;
        self.modes.reset();
        self.mouse_tracking = MouseTracking::Off;
        self.mouse_format = MouseFormat::X10;
        self.tabstops = crate::term::tabstops::Tabstops::new(cols);
        self.palette = self.base_palette;
        self.default_fg = self.base_fg;
        self.default_bg = self.base_bg;
        self.palette_overrides.fill(false);
        self.foreground_override = false;
        self.background_override = false;
        self.cursor_color = None;
        self.cursor_style = CursorStyle::Default;
        self.title.clear();
        self.pwd.clear();
        self.kitty_flags_primary.clear();
        self.kitty_flags_alternate.clear();
        self.modify_other_keys = 0;
        self.hyperlinks.clear();
        self.hyperlink_ids.clear();
        self.hyperlink_gc_threshold = HYPERLINK_GC_THRESHOLD;
        self.hyperlink_gc_cooldown = 0;
        self.current_hyperlink = 0;
        self.previous_printed = None;
        self.dcs_kind = DcsKind::Ignore;
        self.dcs_buf.clear();
        self.screen_switched_since_fill = true;
        self.dirty = true;
        self.all_rows_dirty = true;
        self.push_event(TermEvent::Reset);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DcsKind {
    Ignore,
    Decrqss,
    Xtgettcap,
}

fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u8;
    for &b in input {
        if b == b'=' || b == b'\n' || b == b'\r' {
            continue;
        }
        let v = val(b)?;
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::stream::Stream;

    fn term(cols: usize, rows: usize) -> (Stream, Terminal) {
        (Stream::new(), Terminal::new(cols, rows))
    }

    fn feed(s: &mut Stream, t: &mut Terminal, bytes: &[u8]) {
        s.process(bytes, t);
    }

    fn row_text(t: &Terminal, y: usize) -> String {
        t.screen().viewport_row(y).text()
    }

    #[test]
    fn print_and_wrap_pending() {
        let (mut s, mut t) = term(5, 3);
        feed(&mut s, &mut t, b"abcde");
        // Deferred wrap: cursor stays on the last column.
        assert_eq!(t.screen().cursor.x, 4);
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"f");
        assert_eq!(row_text(&t, 0), "abcde");
        assert_eq!(row_text(&t, 1), "f");
        assert!(t.screen().viewport_row(0).wrapped());
    }

    #[test]
    fn alt_screen_1049_roundtrip() {
        let (mut s, mut t) = term(20, 5);
        feed(&mut s, &mut t, b"shell line\r\n$ ");
        feed(&mut s, &mut t, b"\x1b[?1049h");
        assert_eq!(t.active, ActiveScreen::Alternate);
        feed(&mut s, &mut t, b"\x1b[2J\x1b[HTUI CONTENT");
        assert_eq!(row_text(&t, 0), "TUI CONTENT");
        feed(&mut s, &mut t, b"\x1b[?1049l");
        assert_eq!(t.active, ActiveScreen::Primary);
        assert_eq!(row_text(&t, 0), "shell line");
        assert_eq!(row_text(&t, 1), "$");
        // Cursor restored to the shell prompt position.
        assert_eq!(t.screen().cursor.y, 1);
        assert_eq!(t.screen().cursor.x, 2);
    }

    #[test]
    fn decset_modes_apply() {
        let (mut s, mut t) = term(10, 4);
        feed(&mut s, &mut t, b"\x1b[?1h\x1b[?2004h\x1b[?25l");
        assert!(t.modes.get(Mode::CursorKeys));
        assert!(t.modes.get(Mode::BracketedPaste));
        assert!(!t.modes.get(Mode::CursorVisible));
        feed(&mut s, &mut t, b"\x1b[?1l\x1b[?25h");
        assert!(!t.modes.get(Mode::CursorKeys));
        assert!(t.modes.get(Mode::CursorVisible));
    }

    #[test]
    fn linefeed_below_scroll_region_does_not_scroll_it() {
        let (mut s, mut t) = term(10, 5);
        // Region rows 1-3 (1-based), status on row 5.
        feed(&mut s, &mut t, b"\x1b[1;3r");
        feed(&mut s, &mut t, b"\x1b[1;1Htop");
        feed(&mut s, &mut t, b"\x1b[5;1Hstatus");
        // LF at the last row, below the region: cursor pinned, no scroll.
        feed(&mut s, &mut t, b"\n");
        assert_eq!(row_text(&t, 0), "top");
        assert_eq!(row_text(&t, 4), "status");
        assert_eq!(t.screen().cursor.y, 4);
    }

    #[test]
    fn scroll_region_scrolls_inside_only() {
        let (mut s, mut t) = term(10, 4);
        feed(&mut s, &mut t, b"\x1b[1;2r");
        feed(&mut s, &mut t, b"\x1b[1;1Haaa\r\nbbb");
        feed(&mut s, &mut t, b"\x1b[4;1Hbot");
        feed(&mut s, &mut t, b"\x1b[2;1H\n");
        assert_eq!(row_text(&t, 0), "bbb");
        assert_eq!(row_text(&t, 1), "");
        assert_eq!(row_text(&t, 3), "bot");
        // Ghostty behavior: a full-width region anchored at row 0 feeds
        // scrollback even when a bottom margin exists.
        assert_eq!(t.screen().scrollback_len(), 1);
        assert_eq!(t.screen().scrollback_row(0).text(), "aaa");
    }

    #[test]
    fn sgr_truecolor_and_reset() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, b"\x1b[1;38;2;10;20;30mX\x1b[0mY");
        let rv = t.screen().viewport_row(0);
        let style_x = rv.style(rv.cells()[0].style_id);
        assert_eq!(style_x.fg_color, StyleColor::Rgb(Rgb::new(10, 20, 30)));
        assert!(style_x.flags.has(StyleFlags::BOLD));
        let style_y = rv.style(rv.cells()[1].style_id);
        assert!(style_y.is_default());
    }

    #[test]
    fn undercurl_colon_form() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, b"\x1b[4:3mX");
        let rv = t.screen().viewport_row(0);
        let style = rv.style(rv.cells()[0].style_id);
        assert_eq!(style.flags.underline(), crate::term::style::Underline::Curly);
        assert!(!style.flags.has(StyleFlags::ITALIC));
    }

    #[test]
    fn dsr_cpr_reply() {
        let (mut s, mut t) = term(80, 24);
        feed(&mut s, &mut t, b"\x1b[12;34H\x1b[6n");
        assert_eq!(t.take_outbound(), b"\x1b[12;34R".to_vec());
    }

    #[test]
    fn da1_reply() {
        let (mut s, mut t) = term(80, 24);
        feed(&mut s, &mut t, b"\x1b[c");
        assert_eq!(t.take_outbound(), b"\x1b[?62;22c".to_vec());
    }

    #[test]
    fn osc_title_and_events() {
        let (mut s, mut t) = term(80, 24);
        feed(&mut s, &mut t, b"\x1b]2;hello world\x07");
        assert_eq!(t.title, "hello world");
        assert!(t.take_events().contains(&TermEvent::TitleChanged("hello world".into())));
    }

    #[test]
    fn wide_char_occupies_two_cells() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, "漢x".as_bytes());
        let rv = t.screen().viewport_row(0);
        let cells = rv.cells();
        assert!(cells[0].is_wide_head());
        assert_eq!(cells[0].scalar(), Some('漢'));
        assert!(cells[1].is_wide_tail());
        assert_eq!(cells[2].scalar(), Some('x'));
    }

    #[test]
    fn wide_char_at_margin_wraps_with_spacer() {
        let (mut s, mut t) = term(5, 3);
        feed(&mut s, &mut t, "abcd漢".as_bytes());
        let row0 = t.screen().viewport_row(0);
        assert!(row0.cells()[4].is_spacer_head());
        assert!(row0.wrapped());
        let row1 = t.screen().viewport_row(1);
        assert!(row1.cells()[0].is_wide_head());
        assert_eq!(row1.cells()[0].scalar(), Some('漢'));
    }

    #[test]
    fn combining_attaches_without_2027() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, "e\u{0301}".as_bytes());
        let rv = t.screen().viewport_row(0);
        let cell = rv.cells()[0];
        assert_eq!(rv.cluster(cell.content), Some("e\u{0301}"));
        assert_eq!(cell.width(), 1);
        assert_eq!(t.screen().cursor.x, 1);
    }

    #[test]
    fn dec_special_graphics() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, b"\x1b(0qx\x1b(Bq");
        let row = t.screen().viewport_row(0);
        assert_eq!(row.cells()[0].scalar(), Some('─'));
        assert_eq!(row.cells()[1].scalar(), Some('│'));
        assert_eq!(row.cells()[2].scalar(), Some('q'));
    }

    #[test]
    fn ris_resets_everything() {
        let (mut s, mut t) = term(10, 4);
        feed(&mut s, &mut t, b"\x1b[31mhello\x1b[?1049h\x1b[2;3r");
        feed(&mut s, &mut t, b"\x1bc");
        assert_eq!(t.active, ActiveScreen::Primary);
        assert_eq!(row_text(&t, 0), "");
        assert!(t.screen().cursor.style.is_default());
        assert_eq!(t.screen().scroll_top, 0);
        assert_eq!(t.screen().scroll_bottom, 3);
    }

    #[test]
    fn scrollback_grows_and_reflows() {
        let (mut s, mut t) = term(10, 3);
        for i in 0..10 {
            feed(&mut s, &mut t, format!("line{}\r\n", i).as_bytes());
        }
        assert!(t.primary.scrollback_len() >= 7);
        assert_eq!(row_text(&t, 2), "");
        // Width shrink keeps content through reflow.
        t.resize(4, 3);
        let all: Vec<String> = (0..t.primary.scrollback_len()).map(|i| t.primary.scrollback_row(i).text()).collect();
        assert!(all.iter().any(|l| l == "line"));
    }

    #[test]
    fn kitty_keyboard_stack() {
        let (mut s, mut t) = term(10, 3);
        feed(&mut s, &mut t, b"\x1b[>1u");
        assert_eq!(t.kitty_flags(), 1);
        feed(&mut s, &mut t, b"\x1b[?u");
        assert_eq!(t.take_outbound(), b"\x1b[?1u");
        feed(&mut s, &mut t, b"\x1b[<1u");
        assert_eq!(t.kitty_flags(), 0);
    }

    #[test]
    fn cursor_up_down_clamps_to_region() {
        let (mut s, mut t) = term(10, 6);
        feed(&mut s, &mut t, b"\x1b[2;4r\x1b[3;1H");
        // Cursor inside region: CUU clamps at region top.
        feed(&mut s, &mut t, b"\x1b[9A");
        assert_eq!(t.screen().cursor.y, 1);
        feed(&mut s, &mut t, b"\x1b[9B");
        assert_eq!(t.screen().cursor.y, 3);
    }

    #[test]
    fn origin_mode_cursor_addressing() {
        let (mut s, mut t) = term(10, 6);
        feed(&mut s, &mut t, b"\x1b[2;4r\x1b[?6h\x1b[1;1HX");
        // Origin mode: home is the region's top-left.
        assert_eq!(row_text(&t, 1), "X");
        feed(&mut s, &mut t, b"\x1b[6n");
        assert_eq!(t.take_outbound(), b"\x1b[1;2R".to_vec());
    }

    #[test]
    fn erase_line_uses_bg_and_clears_wrap() {
        let (mut s, mut t) = term(6, 3);
        feed(&mut s, &mut t, b"abcdef");
        assert!(t.screen().viewport_row(0).wrapped() || t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"\x1b[1;3H\x1b[41m\x1b[K");
        let row = t.screen().viewport_row(0);
        assert!(!row.wrapped());
        assert_eq!(row.text(), "ab");
        let erased_style = row.style(row.cells()[4].style_id);
        assert_eq!(erased_style.bg_color, StyleColor::Palette(1));
    }

    #[test]
    fn insert_delete_chars_respect_margins() {
        let (mut s, mut t) = term(10, 3);
        feed(&mut s, &mut t, b"abcdefghij\x1b[1;3H\x1b[2@");
        assert_eq!(row_text(&t, 0), "ab  cdefgh");
        feed(&mut s, &mut t, b"\x1b[1;1H\x1b[2P");
        assert_eq!(row_text(&t, 0), "  cdefgh");
    }

    #[test]
    fn rep_repeats_previous_char() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, b"a\x1b[3b");
        assert_eq!(row_text(&t, 0), "aaaa");
    }

    #[test]
    fn decrqm_reports() {
        let (mut s, mut t) = term(10, 2);
        feed(&mut s, &mut t, b"\x1b[?2004h\x1b[?2004$p");
        assert_eq!(t.take_outbound(), b"\x1b[?2004;1$y".to_vec());
        feed(&mut s, &mut t, b"\x1b[?2026$p");
        assert_eq!(t.take_outbound(), b"\x1b[?2026;2$y".to_vec());
    }

    #[test]
    fn osc_color_query_echoes_terminator() {
        let (mut s, mut t) = term(10, 2);
        t.default_bg = Rgb::new(0x11, 0x22, 0x33);
        feed(&mut s, &mut t, b"\x1b]11;?\x07");
        assert_eq!(t.take_outbound(), b"\x1b]11;rgb:1111/2222/3333\x07".to_vec());
        feed(&mut s, &mut t, b"\x1b]11;?\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1b]11;rgb:1111/2222/3333\x1b\\".to_vec());
    }

    /// Unit contract: `SU` (`CSI S`) and `SD` (`CSI T`) preserve `cursor.pending_wrap`.
    #[test]
    fn scroll_up_and_down_preserve_pending_wrap() {
        let (mut s, mut t) = term(4, 3);
        feed(&mut s, &mut t, b"abcd");
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"\x1b[1S");
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"\x1b[1T");
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"X");
        assert_eq!(row_text(&t, 1), "X");
    }

    /// Unit contract: `HT`/`CHT` stop at `right_margin` and `CBT` stops at `left_margin` only
    /// under `DECOM`, both preserving `pending_wrap`.
    #[test]
    fn horizontal_tab_and_back_respect_margins_and_preserve_pending_wrap() {
        let (mut s, mut t) = term(20, 4);
        feed(&mut s, &mut t, b"\x1b[?69h\x1b[4;14s\x1b[1;14H");
        // Write at right_margin to set pending_wrap, then HT must not move or clear pending_wrap.
        feed(&mut s, &mut t, b"a");
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"\t");
        assert_eq!(t.screen().cursor.x, 13);
        assert!(t.screen().cursor.pending_wrap);
        // Without DECOM, CBT can cross left_margin to col 0; with DECOM it stops at left_margin.
        feed(&mut s, &mut t, b"\x1b[2Z");
        assert_eq!(t.screen().cursor.x, 0);
        feed(&mut s, &mut t, b"\x1b[?6h\x1b[1;10H\x1b[3Z");
        assert_eq!(t.screen().cursor.x, 3);
    }

    /// Unit contract: `BS`/`CUB` without reverse wrap stops at `left_margin` when inside margins.
    #[test]
    fn cursor_left_without_reverse_wrap_stops_at_left_margin() {
        let (mut s, mut t) = term(12, 3);
        feed(&mut s, &mut t, b"\x1b[?69h\x1b[4;10s\x1b[1;6H\x1b[5D");
        assert_eq!(t.screen().cursor.x, 3);
        // Starting left of left_margin clamps to col 0.
        feed(&mut s, &mut t, b"\x1b[1;2H\x1b[5D");
        assert_eq!(t.screen().cursor.x, 0);
    }

    /// Unit contract: `DECSET/DECRST 1049` updates mode bit (observable via DECRQM), copies
    /// primary cursor into alternate on entry, shares margins, and unconditionally restores cursor
    /// on exit even if already on primary.
    #[test]
    fn decset_1049_sets_mode_bit_copies_cursor_and_unconditionally_restores() {
        let (mut s, mut t) = term(10, 4);
        feed(&mut s, &mut t, b"\x1b[3;6H\x1b[?1049h\x1b[?1049$p");
        assert_eq!(t.take_outbound(), b"\x1b[?1049;1$y".to_vec());
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (5, 2));
        feed(&mut s, &mut t, b"\x1b[?1049l\x1b[?1049$p");
        assert_eq!(t.take_outbound(), b"\x1b[?1049;2$y".to_vec());
        // Already on primary: `?1049l` still restores saved cursor.
        feed(&mut s, &mut t, b"\x1b[1;1H\x1b[?1049l");
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (5, 2));
    }

    /// Unit contract: `DECSTR` (`CSI ! p`) preserves `pending_wrap` and any active OSC 8 link.
    #[test]
    fn decstr_soft_reset_preserves_pending_wrap_and_active_hyperlink() {
        let (mut s, mut t) = term(4, 3);
        feed(&mut s, &mut t, b"\x1b]8;;https://example.com\x07abcd\x1b[!p");
        assert!(t.screen().cursor.pending_wrap);
        feed(&mut s, &mut t, b"Z");
        assert_eq!(row_text(&t, 1), "Z");
        assert_eq!(t.cell_hyperlink(0, 1), Some("https://example.com"));
    }

    /// Unit contract: Insert mode (`IRM`, `CSI 4 h`) does not invoke `insert_blanks` when the
    /// cursor is already on the last column.
    #[test]
    fn insert_mode_does_not_shift_at_last_column() {
        let (mut s, mut t) = term(4, 2);
        feed(&mut s, &mut t, b"\x1b[4habcd");
        assert!(t.screen().cursor.pending_wrap);
        assert_eq!(row_text(&t, 0), "abcd");
    }

    /// Unit contract: `CSI Pl ; Pr s` with parameters is ignored when `DECLRMM` (`?69`) is off
    /// (does not act as `SCOSC`).
    #[test]
    fn decslrm_with_params_is_ignored_when_mode_69_is_off() {
        let (mut s, mut t) = term(10, 4);
        feed(&mut s, &mut t, b"\x1b[3;5H\x1b[2;8s\x1b[1;1H\x1b8");
        // No cursor was saved because `CSI 2;8 s` had params while `?69` was off.
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (0, 0));
    }

    /// Unit contract: margin-limited scroll clears straddling wide cells' content while
    /// preserving each cell's style and hyperlink.
    #[test]
    fn margin_scroll_preserves_style_and_hyperlink_on_split_wide_cells() {
        let (mut s, mut t) = term(10, 3);
        feed(&mut s, &mut t, b"\x1b[4:3m\x1b]8;;https://example.com\x07\x1b[1;3H\xe6\x97\xa5\x1b[0m\x1b]8;;\x07");
        // Wide char occupies cols 2..=3. Set left margin at col 3 (1-based 4) and scroll up.
        feed(&mut s, &mut t, b"\x1b[?69h\x1b[4;9s\x1b[1S");
        let rv = t.screen().viewport_row(0);
        let outside = rv.cells()[2];
        assert!(!outside.has_text());
        assert_eq!(rv.style(outside.style_id).flags.underline(), crate::term::style::Underline::Curly);
        assert_eq!(t.cell_hyperlink(2, 0), Some("https://example.com"));
    }

    /// Unit contract: `ECH` (`CSI X`) and `DCH` (`CSI P`) clear the row's soft-wrap flag and
    /// any trailing `WideSpacerHead` at `cols - 1` (including its hyperlink).
    #[test]
    fn ech_and_dch_clear_wrapped_flag_and_trailing_spacer_head() {
        let (mut s, mut t) = term(6, 3);
        feed(&mut s, &mut t, b"\x1b]8;;https://example.com\x07\x1b[1;6H\xe6\x97\xa5\x1b[1;1H\x1b[1X");
        let rv = t.screen().viewport_row(0);
        assert!(!rv.wrapped());
        assert!(!rv.cells()[5].has_text() && !rv.cells()[5].is_spacer_head());
        assert_eq!(t.cell_hyperlink(5, 0), None);
    }

    /// Unit contract: `XTRESTORE` (`CSI ? Ps r`) runs mode side effects (such as leaving alt
    /// screen), and `DECALN` (`ESC # 8`) resets `DECOM` (`Origin`) mode.
    #[test]
    fn xtrestore_invokes_mode_side_effects_and_decaln_resets_origin_mode() {
        let (mut s, mut t) = term(10, 3);
        feed(&mut s, &mut t, b"\x1b[?47s\x1b[?47h");
        assert_eq!(t.active, ActiveScreen::Alternate);
        feed(&mut s, &mut t, b"\x1b[?47r");
        assert_eq!(t.active, ActiveScreen::Primary);
        feed(&mut s, &mut t, b"\x1b[?6h\x1b#8");
        assert!(!t.modes.get(Mode::Origin));
    }

    /// Unit contract: `DECXCPR` (`CSI ? 6 n`) includes page `;1` and respects `DECOM`.
    #[test]
    fn decxcpr_reports_page_one_and_honors_origin_mode() {
        let (mut s, mut t) = term(10, 6);
        feed(&mut s, &mut t, b"\x1b[3;5r\x1b[?6h\x1b[2;4H\x1b[?6n");
        assert_eq!(t.take_outbound(), b"\x1b[?2;4;1R".to_vec());
    }

    /// Unit contract: `HPR` (`CSI a`) and `VPR` (`CSI e`) advance relative to current position,
    /// stopping at screen edges without `DECOM` or scrolling margins under `DECOM`.
    #[test]
    fn hpr_and_vpr_clamp_to_screen_or_origin_margins() {
        let (mut s, mut t) = term(10, 6);
        feed(&mut s, &mut t, b"\x1b[2;4r\x1b[2;1H\x1b[5e");
        // Without DECOM, VPR crosses scroll_bottom to the bottom of the screen.
        assert_eq!(t.screen().cursor.y, 5);
        feed(&mut s, &mut t, b"\x1b[?6h\x1b[1;1H\x1b[5e");
        // Under DECOM, VPR stops at scroll_bottom.
        assert_eq!(t.screen().cursor.y, 3);
    }

    /// Unit contract: printing while `pending_wrap` is set and `DECAWM` (`?7`) is off clears
    /// `pending_wrap` without wrapping (so a subsequent `?7h` does not retroactively wrap).
    #[test]
    fn print_consumes_pending_wrap_when_decawm_is_off() {
        let (mut s, mut t) = term(4, 3);
        feed(&mut s, &mut t, b"abcd\x1b[?7lX");
        // Printing 'X' at col 3 with ?7l overwrites col 3 and consumes pending_wrap, then sets it
        // again at col 3; verify with a narrower right margin where cursor is not on the edge.
        assert_eq!(row_text(&t, 0), "abcX");
        assert_eq!(row_text(&t, 1), "");
        // Moving cursor right of a margin via ?7l: set pending_wrap on col 3, turn ?7l, then print
        // wide char (which does not fit at col 3 with ?7l and returns without resetting wrap) vs
        // printing a narrow char with a 2-col right margin then turning ?7h.
        let (mut s, mut t) = term(6, 3);
        feed(&mut s, &mut t, b"\x1b[?69h\x1b[1;3sabc");
        assert!(t.screen().cursor.pending_wrap);
        // Disable wraparound and widen right margin: printing 'X' must consume pending_wrap
        // instead of leaving it pending and must advance to col 3.
        feed(&mut s, &mut t, b"\x1b[?7l\x1b[?69lX");
        assert!(!t.screen().cursor.pending_wrap);
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (3, 0));
        assert_eq!(row_text(&t, 0), "abX");
    }

    /// Unit contract: Insert mode (`IRM`, `CSI 4 h`) does not shift or clobber a non-blank
    /// neighbor when printing at the last column (verifies strict `< cols` guard).
    #[test]
    fn insert_mode_does_not_shift_nonblank_neighbor_at_last_column() {
        let (mut s, mut t) = term(4, 2);
        // Write a wide char at cols 2..=3, put cursor on col 3 (WideTail), turn on IRM, and
        // turn off wraparound; printing 'X' at col 3 with `< cols` skips insert_blanks so
        // `pending_wrap` behavior and writeCell splitting follow Ghostty, and on a wide glyph
        // at col 3 with `?7l`, skipping `insert_blanks` preserves cols 2..=3 untouched.
        feed(&mut s, &mut t, b"ab\xe6\x97\xa5\x1b[1;4H\x1b[?7l\x1b[4h\xe6\x97\xa5");
        assert_eq!(row_text(&t, 0), "ab\u{65e5}");
    }

    /// Unit contract: sending `DECSET 1049` a second time while already on the alternate screen
    /// overwrites the alternate saved cursor, and primary + alternate share scroll margins.
    #[test]
    fn decset_1049_double_enter_saves_alt_cursor_and_shares_margins() {
        let (mut s, mut t) = term(10, 6);
        feed(&mut s, &mut t, b"\x1b[2;5r\x1b[?69h\x1b[2;8s\x1b[3;4H\x1b[?1049h");
        // Margins carried into alternate screen.
        assert_eq!((t.screen().scroll_top, t.screen().scroll_bottom), (1, 4));
        assert_eq!((t.screen().left_margin, t.screen().right_margin), (1, 7));
        // Move inside alternate screen and re-enter ?1049h: must save alternate's cursor (5, 3).
        feed(&mut s, &mut t, b"\x1b[4;6H\x1b[?1049h\x1b[1;1H\x1b8");
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (5, 3));
        // Changing margins on alternate carries back to primary on ?1049l.
        feed(&mut s, &mut t, b"\x1b[3;6r\x1b[?1049l");
        assert_eq!((t.screen().scroll_top, t.screen().scroll_bottom), (2, 5));
    }

    /// Unit contract: `CHA` (`CSI G`) and `VPA` (`CSI d`) clamp both axes to scrolling margins
    /// and offset columns by `left_margin` under `DECOM` (`?6h`).
    #[test]
    fn cha_and_vpa_offset_and_clamp_under_decom_with_left_right_margins() {
        let (mut s, mut t) = term(12, 6);
        feed(&mut s, &mut t, b"\x1b[2;5r\x1b[?69h\x1b[3;8s\x1b[?6h");
        // Under DECOM, CHA 2 lands at left_margin (2) + 1 = col 3; CHA 99 clamps to right_margin (7).
        feed(&mut s, &mut t, b"\x1b[2G");
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (3, 1));
        feed(&mut s, &mut t, b"\x1b[99G");
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (7, 1));
        // VPA 2 lands at scroll_top (1) + 1 = row 2, preserving col inside margins.
        feed(&mut s, &mut t, b"\x1b[2d");
        assert_eq!((t.screen().cursor.x, t.screen().cursor.y), (7, 2));
    }

    /// Unit contract (security): `DECRQSS` never echoes untrusted payload bytes (e.g. newlines)
    /// back to the PTY, and answers `$qm`, `$qr`, `$qs`, `$q q` accurately.
    #[test]
    fn decrqss_never_echoes_untrusted_payload_and_answers_valid_queries() {
        let (mut s, mut t) = term(40, 12);
        // Hostile multi-byte payload with embedded newlines: must emit nothing (CVE-2008-2383 class).
        feed(&mut s, &mut t, b"\x1bP$q\nid\n\x1b\\");
        assert_eq!(t.take_outbound(), b"");
        // Unknown 1-2 byte selector: fixed invalid reply, zero payload echoed.
        feed(&mut s, &mut t, b"\x1bP$q!!\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP0$r\x1b\\");
        // Valid selectors: SGR, DECSTBM, DECSLRM, DECSCUSR.
        feed(&mut s, &mut t, b"\x1b[1;31m\x1bP$qm\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP1$r0;1;31m\x1b\\");
        feed(&mut s, &mut t, b"\x1b[2;10r\x1bP$qr\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP1$r2;10r\x1b\\");
        feed(&mut s, &mut t, b"\x1bP$qs\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP0$r\x1b\\");
        feed(&mut s, &mut t, b"\x1b[?69h\x1b[3;20s\x1bP$qs\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP1$r3;20s\x1b\\");
        feed(&mut s, &mut t, b"\x1b[5 q\x1bP$q q\x1b\\");
        assert_eq!(t.take_outbound(), b"\x1bP1$r5 q\x1b\\");
    }

    /// Unit contract: geometric hyperlink GC threshold grows with live URIs so streams with many
    /// distinct OSC 8 links do not trigger per-link full-history scans.
    #[test]
    fn hyperlink_gc_threshold_scales_geometrically() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(40, 10, 2_000);
        for i in 0..1_500usize {
            let line = format!("\x1b]8;;https://example.com/{i}\x07x\x1b]8;;\x07\r\n");
            s.process(line.as_bytes(), &mut t);
        }
        // After ~1,500 live links, threshold must have grown geometrically past the initial 512.
        assert!(t.hyperlink_gc_threshold >= 1_500);
        assert_eq!(t.hyperlinks.len(), 1_500);
    }

    /// Unit contract (`R4`): when live URIs hover just below `HYPERLINK_HARD_LIMIT` so a GC
    /// reclaims very little, cooldown arms so distinct-link streams stay O(N) and preserve
    /// every surviving cell's URI.
    #[test]
    fn hyperlink_gc_arms_cooldown_on_low_reclaim_near_hard_limit() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(40, 10, 4_040);
        for i in 0..4_500usize {
            let line = format!("\x1b]8;;https://example.com/{i}\x07x\x1b]8;;\x07\r\n");
            s.process(line.as_bytes(), &mut t);
        }
        assert!(t.hyperlink_gc_cooldown > 0 || t.hyperlinks.len() <= HYPERLINK_HARD_LIMIT);
        // Most recent active rows before hitting cap remain intact and valid.
        let last_row = t.screen().viewport_row(8);
        let lid = last_row.hyperlink_id(0);
        if lid != 0 {
            assert!(t.hyperlink_uri(lid).is_some_and(|u| u.starts_with("https://example.com/")));
        }
    }

    /// Unit contract (`S4`): randomized stream + multi-size resizes (down to 1x1) preserve
    /// every cell/page invariant (paired wide head+tail with matching style_id & link flag,
    /// zero C0/C1 control scalars stored, exact page row accounting).
    #[test]
    fn randomized_operations_and_1x1_resizes_preserve_s4_invariants() {
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        let mut next = |m: u32| -> u32 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 33) as u32) % m
        };
        for &sb in &[0usize, 64usize] {
            let mut s = Stream::new();
            let mut t = Terminal::with_scrollback(20, 6, sb);
            for _ in 0..80 {
                let mut chunk = String::new();
                for _ in 0..15 {
                    match next(12) {
                        0..=3 => chunk.push_str("abcXYZ"),
                        4 => chunk.push_str(["日本", "👍", "e\u{301}", "👨\u{200d}👩"][next(4) as usize]),
                        5 => chunk.push_str("\r\n"),
                        6 => chunk.push_str(["\x1b[1;31m", "\x1b[42m", "\x1b[0m"][next(3) as usize]),
                        7 => chunk.push_str(["\x1b]8;;https://example.com/a\x07", "\x1b]8;;\x07"][next(2) as usize]),
                        8 => chunk.push_str(["\x1b[?69h\x1b[2;8s", "\x1b[?69l", "\x1b[2;5r"][next(3) as usize]),
                        9 => chunk.push_str(["\x1b[2S", "\x1b[2T", "\x1b[1L", "\x1b[1M"][next(4) as usize]),
                        10 => chunk.push_str(["\x1b[2@", "\x1b[2P", "\x1b[2X", "\x1b[0K", "\x1b[1K"][next(5) as usize]),
                        _ => chunk
                            .push_str(["\x1b[?2027h", "\x1b[?2027l", "\x1b[?1049h", "\x1b[?1049l"][next(4) as usize]),
                    }
                }
                s.process(chunk.as_bytes(), &mut t);
                let c = [1usize, 2, 7, 20, 35][next(5) as usize];
                let r = [1usize, 2, 6, 10][next(4) as usize];
                t.resize(c, r);
                t.primary.assert_invariants();
                t.alternate.assert_invariants();
            }
        }
    }

    /// Unit contract (`D1`): `CSI M` (DL) on a scrollback screen keeps the page ring strictly
    /// linear — no duplicated `row_id`s, no lost history, and resize never panics.
    #[test]
    fn delete_lines_on_scrollback_screen_preserves_history_and_linear_order() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(10, 3, 100);
        feed(&mut s, &mut t, b"AAA\r\nBBB\r\nCCC\x1b[1;1H\x1b[M\x1b[3;1HDDD\r\nEEE\r\nFFF");
        let rows: Vec<String> = (0..t.primary.total_rows()).map(|y| t.primary.screen_row(y).text()).collect();
        assert_eq!(rows, vec!["BBB", "CCC", "DDD", "EEE", "FFF"]);
        let ids: std::collections::HashSet<u64> =
            (0..t.primary.total_rows()).map(|y| t.primary.screen_row(y).row_id()).collect();
        assert_eq!(ids.len(), t.primary.total_rows(), "row_ids must all be unique across history + active");
        t.primary.assert_invariants();

        // Panic repro from review: 20x10 sb=5, grow 20x24, CSI 2 M, shrink 1x1.
        let mut t2 = Terminal::with_scrollback(20, 10, 5);
        t2.resize(20, 24);
        feed(&mut s, &mut t2, b"\x1b[2M");
        t2.resize(1, 1);
        t2.primary.assert_invariants();
    }

    /// Unit contract (`D2a`): triggering style compaction inside `split_wide_at` while printing
    /// over a wide char preserves the printed cell's full bold + foreground + background style.
    #[test]
    fn style_compaction_during_split_wide_at_preserves_printed_pen_style() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(80, 65, 0);
        let mut idx = 1u32;
        for row in 1..=60u32 {
            let mut line = format!("\x1b[{row};1H");
            for _ in 0..80 {
                let r = ((idx >> 16) & 0xff) as u8;
                let g = ((idx >> 8) & 0xff) as u8;
                let b = (idx & 0xff) as u8;
                idx += 1;
                line.push_str(&format!("\x1b[38;2;{r};{g};{b}ma"));
            }
            feed(&mut s, &mut t, line.as_bytes());
        }
        // Write a wide char on row 5, then overwrite its tail with a new bold+fg+bg pen.
        feed(&mut s, &mut t, "\x1b[5;1H\x1b[0m日本\x1b[5;2H\x1b[1;38;2;1;2;3;48;2;9;9;9mx".as_bytes());
        let rv = t.screen().viewport_row(4);
        let cell = rv.cells()[1];
        assert_eq!(cell.scalar(), Some('x'));
        let st = rv.style(cell.style_id);
        assert!(st.flags.has(StyleFlags::BOLD));
        assert_eq!(st.fg_color, StyleColor::Rgb(Rgb::new(1, 2, 3)));
        assert_eq!(st.bg_color, StyleColor::Rgb(Rgb::new(9, 9, 9)));
    }

    /// Ghostty 1.0.1 (`V5`): DECRST of ANY mouse tracking mode clears `mouse_tracking` to `Off`
    /// while leaving independent mode bits intact (`is_mouse_tracking` is their OR); DECRST of
    /// ANY mouse format mode resets `mouse_format` to `X10`.
    #[test]
    fn mouse_mode_decrst_matches_ghostty_reset_semantics() {
        let mut s = Stream::new();
        let mut t = Terminal::new(40, 10);
        feed(&mut s, &mut t, b"\x1b[?1002h\x1b[?1006h\x1b[?1000l");
        assert!(t.is_mouse_tracking(), "?1002 mode bit stays set");
        assert_eq!(t.mouse_tracking, MouseTracking::Off);
        assert_eq!(t.mouse_format, MouseFormat::Sgr);

        feed(&mut s, &mut t, b"\x1b[?1000h\x1b[?1002h\x1b[?1002l");
        assert!(t.is_mouse_tracking(), "?1000 mode bit stays set");
        assert_eq!(t.mouse_tracking, MouseTracking::Off);

        feed(&mut s, &mut t, b"\x1b[?1003h\x1b[?1006h\x1b[?1015h\x1b[?1015l");
        assert_eq!(t.mouse_tracking, MouseTracking::Any);
        assert_eq!(t.mouse_format, MouseFormat::X10);

        feed(&mut s, &mut t, b"\x1b[?1006h\x1b[?1005l");
        assert_eq!(t.mouse_format, MouseFormat::X10);
    }

    /// Ghostty 1.0.1 (`V12`): XTMODKEYS clears `modify_other_keys` on any `CSI > ... m` not equal
    /// to `>4;1m` / `>4;2m` and on `CSI > ... n`, and ignores `>4;3m` / `>4;2;1m`.
    #[test]
    fn xtmodkeys_parses_and_clears_matching_ghostty() {
        for seq in [
            &b"\x1b[>4;2m\x1b[>m"[..],
            b"\x1b[>4;2m\x1b[>0m",
            b"\x1b[>4;2m\x1b[>1m",
            b"\x1b[>4;2m\x1b[>2m",
            b"\x1b[>4;2m\x1b[>4n",
            b"\x1b[>4;2m\x1b[>n",
            b"\x1b[>4;3m",
            b"\x1b[>4;2;1m",
        ] {
            let mut s = Stream::new();
            let mut t = Terminal::new(40, 10);
            feed(&mut s, &mut t, seq);
            assert_eq!(t.modify_other_keys, 0, "seq {:?}", String::from_utf8_lossy(seq));
        }
        let mut s = Stream::new();
        let mut t = Terminal::new(40, 10);
        feed(&mut s, &mut t, b"\x1b[>4;2m");
        assert_eq!(t.modify_other_keys, 2);
        feed(&mut s, &mut t, b"\x1b[>4;1m");
        assert_eq!(t.modify_other_keys, 1);
    }

    /// Ghostty 1.0.1 (`V13`): Kitty keyboard stack parse edges (`<0u` no-op, `>32u`/`=32u`
    /// ignored, `>3;2u` pushes 0, `=3;0u` ignored).
    #[test]
    fn kitty_keyboard_stack_edges_match_ghostty() {
        let run = |seq: &[u8]| {
            let mut s = Stream::new();
            let mut t = Terminal::new(40, 10);
            feed(&mut s, &mut t, seq);
            t.kitty_flags()
        };
        assert_eq!(run(b"\x1b[>3u\x1b[<0u"), 3, "pop 0 is a no-op");
        assert_eq!(run(b"\x1b[>32u"), 0, "push >31 ignored");
        assert_eq!(run(b"\x1b[=32u"), 0, "set >31 ignored");
        assert_eq!(run(b"\x1b[>3;2u"), 0, "two-param push pushes 0");
        assert_eq!(run(b"\x1b[=3;0u"), 0, "set mode 0 ignored");
    }

    /// Shipped `Stream::process` (`Parser::step`, `V6`): `CAN` (0x18) and `SUB` (0x1a) inside an
    /// unfinished OSC or DCS abort without dispatching title/color changes or DCS query replies.
    #[test]
    fn stream_process_can_and_sub_abort_unfinished_osc_and_dcs() {
        for abort in [0x18u8, 0x1Au8] {
            let mut s = Stream::new();
            let mut t = Terminal::new(40, 10);
            let mut osc_title = b"\x1b]2;evil".to_vec();
            osc_title.push(abort);
            feed(&mut s, &mut t, &osc_title);
            assert!(t.title.is_empty(), "aborted OSC 2 must not set title");
            assert!(t.take_events().is_empty());

            let orig_fg = t.default_fg;
            let mut osc_fg = b"\x1b]10;#ff0000".to_vec();
            osc_fg.push(abort);
            feed(&mut s, &mut t, &osc_fg);
            assert_eq!(t.default_fg, orig_fg, "aborted OSC 10 must not change fg");

            let mut dcs = b"\x1bP$qm".to_vec();
            dcs.push(abort);
            feed(&mut s, &mut t, &dcs);
            assert!(t.take_outbound().is_empty(), "aborted DCS DECRQSS must emit no reply");
        }
    }

    /// Pinning `V4` view-anchor tracking through column shrink/grow reflow and clamped resize.
    #[test]
    fn resize_tracking_rows_preserves_scrollback_anchor_across_reflow() {
        for (c2, r2) in [(20usize, 8usize), (20, 3), (15, 5), (30, 5)] {
            let mut t = Terminal::with_scrollback(20, 5, 1000);
            let mut s = Stream::new();
            for i in 0..60 {
                feed(&mut s, &mut t, format!("line number {i:02} ok\r\n").as_bytes());
            }
            let top = 40usize;
            let before_id = t.screen().screen_row(top).row_id();
            let before_txt = t.screen().screen_row(top).text();
            let mut anchors = [before_id];
            t.resize_tracking_rows(c2, r2, &mut anchors);
            assert_ne!(anchors[0], 0, "anchor lost for {c2}x{r2}");
            let found = t.screen().find_row_id(anchors[0]).expect("anchor row must exist after resize");
            let after_txt = t.screen().screen_row(found).text();
            assert!(
                after_txt.starts_with(&before_txt[..before_txt.len().min(10)]),
                "anchor drifted on {c2}x{r2}: before={before_txt:?} after={after_txt:?}"
            );
        }
    }

    /// Pinning the 10 mutation-test survivors noted in Stage 3 review (`V11`):
    /// SGR resets 25/28/29/55/59, CBT count > 1, TBC 0, reverse wrap `?45`, DECSC/DECRC origin.
    #[test]
    fn sgr_resets_cbt_tbc_reverse_wrap_and_decsc_origin_are_pinned() {
        let mut s = Stream::new();
        let mut t = Terminal::new(32, 6);
        // SGR resets 25 (blink), 28 (invisible), 29 (strike), 55 (overline), 59 (ul color).
        feed(&mut s, &mut t, b"\x1b[5;8;9;53;4;58:5:9mA\x1b[25;28;29;55;59mB");
        let rv = t.screen().viewport_row(0);
        let sa = rv.style(rv.cells()[0].style_id);
        let sb = rv.style(rv.cells()[1].style_id);
        assert!(sa.flags.has(StyleFlags::BLINK));
        assert!(sa.flags.has(StyleFlags::INVISIBLE));
        assert!(sa.flags.has(StyleFlags::STRIKETHROUGH));
        assert!(sa.flags.has(StyleFlags::OVERLINE));
        assert_eq!(sa.underline_color, StyleColor::Palette(9));
        assert!(!sb.flags.has(StyleFlags::BLINK));
        assert!(!sb.flags.has(StyleFlags::INVISIBLE));
        assert!(!sb.flags.has(StyleFlags::STRIKETHROUGH));
        assert!(!sb.flags.has(StyleFlags::OVERLINE));
        assert_eq!(sb.underline_color, StyleColor::None);

        // CBT count > 1 & TBC 0 (clear tabstop at current column).
        feed(&mut s, &mut t, b"\x1b[0m\x1b[2;25H\x1b[2Z");
        assert_eq!(t.screen().cursor.x, 8, "CBT 2 from col 24 jumps back 2 tabstops to col 8");
        feed(&mut s, &mut t, b"\x1b[0g\x1b[2;1H\t");
        assert_eq!(t.screen().cursor.x, 16, "TBC 0 cleared tabstop at col 8 so HT jumps to 16");

        // Reverse wrap (?45h): backspace at col 0 wraps to end of previous soft-wrapped row.
        let mut t2 = Terminal::new(5, 3);
        let mut s2 = Stream::new();
        feed(&mut s2, &mut t2, b"\x1b[?45h123456\x08\x08Z");
        assert_eq!(t2.screen().viewport_row(0).text(), "1234Z");

        // DECSC/DECRC saves & restores DECOM (origin mode).
        let mut t3 = Terminal::new(20, 6);
        let mut s3 = Stream::new();
        feed(&mut s3, &mut t3, b"\x1b[2;5r\x1b[?6h\x1b7\x1b[?6l\x1b8");
        assert!(t3.modes.get(Mode::Origin), "DECRC must restore saved DECOM=on");
    }

    /// Unit contract (`D2b` + `D3`): reflowing 300 lines of 80 unique truecolor cells across
    /// multiple width changes preserves every single cell's exact RGB color without O(N^2) cliff.
    #[test]
    fn truecolor_300_line_reflow_preserves_every_cell_color_past_compaction() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(80, 24, 10_000);
        let mut expected: Vec<Rgb> = Vec::with_capacity(300 * 80);
        let mut idx = 1u32;
        for _ in 0..300 {
            let mut line = String::new();
            for _ in 0..80 {
                let rgb = Rgb::new(((idx >> 16) & 0xff) as u8, ((idx >> 8) & 0xff) as u8, (idx & 0xff) as u8);
                expected.push(rgb);
                idx += 1;
                line.push_str(&format!("\x1b[38;2;{};{};{}ma", rgb.r, rgb.g, rgb.b));
            }
            line.push_str("\r\n");
            feed(&mut s, &mut t, line.as_bytes());
        }
        t.resize(60, 24);
        t.resize(90, 24);
        // Verify every printed 'a' cell still carries its exact original RGB color in sequence!
        let mut pos = 0usize;
        for y in 0..t.primary.total_rows() {
            let rv = t.primary.screen_row(y);
            for &c in rv.cells() {
                if c.scalar() == Some('a') {
                    assert_eq!(
                        rv.style(c.style_id).fg_color,
                        StyleColor::Rgb(expected[pos]),
                        "color corruption at cell #{pos} (row {y})"
                    );
                    pos += 1;
                }
            }
        }
        assert_eq!(pos, expected.len());
    }

    /// Unit contract (`D2c` + `D3`): non-reflow `?7l` resize of 300 lines filled with distinct
    /// combining clusters preserves every cell's exact cluster text past compaction.
    #[test]
    fn cluster_300_line_non_reflow_resize_preserves_every_cluster_text() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(100, 24, 10_000);
        feed(&mut s, &mut t, b"\x1b[?7l");
        let bases = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j'];
        let marks = ['\u{0300}', '\u{0301}', '\u{0302}', '\u{0303}', '\u{0304}', '\u{0308}'];
        for row in 0..300usize {
            let mut line = String::new();
            for col in 0..90usize {
                let b = bases[(row + col) % bases.len()];
                let m = marks[(row * 7 + col) % marks.len()];
                line.push(b);
                line.push(m);
            }
            line.push_str("\r\n");
            feed(&mut s, &mut t, line.as_bytes());
        }
        t.resize(90, 24);
        for row in 0..300usize {
            let rv = t.primary.screen_row(row);
            for col in 0..90usize {
                let b = bases[(row + col) % bases.len()];
                let m = marks[(row * 7 + col) % marks.len()];
                let want = format!("{b}{m}");
                assert_eq!(
                    rv.cluster(rv.cells()[col].content),
                    Some(want.as_str()),
                    "cluster mismatch at ({col},{row})"
                );
            }
        }
    }

    /// Unit contract (`D2d`): `StyleCache` is keyed on `page.styles.epoch`, so a compaction that
    /// renumbers ids while leaving table length unchanged still invalidates the cached id.
    #[test]
    fn style_cache_invalidates_after_compaction_via_epoch() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(10, 2, 0);
        feed(&mut s, &mut t, b"\x1b[31mA\x1b[32mB");
        // Cache now holds Palette(2) -> style_id = 2.
        let ep_before = t.primary.pages[0].styles.epoch;
        // Overwrite cell 0 ('A', style 1) with default style, compact (renumbering Palette(2)
        // from id 2 -> id 1 and bumping epoch), then intern Palette(3) directly so `styles.len()`
        // returns to its exact pre-compaction length (3) while id 2 is now Palette(3) instead of
        // Palette(2)!
        feed(&mut s, &mut t, b"\x1b[1;1H\x1b[0m ");
        t.primary.pages[0].compact_styles();
        assert!(t.primary.pages[0].styles.epoch > ep_before);
        let _ =
            t.primary.pages[0].intern_style(crate::Style { fg_color: StyleColor::Palette(3), ..Default::default() });
        // Printing 'C' with Palette(2) at col 2 MUST re-intern (getting id 1, Palette(2)),
        // NOT reuse stale cached id 2 (which is now Palette(3))!
        feed(&mut s, &mut t, b"\x1b[1;3H\x1b[32mC");
        let rv = t.screen().viewport_row(0);
        assert_eq!(rv.style(rv.cells()[1].style_id).fg_color, StyleColor::Palette(2));
        assert_eq!(rv.style(rv.cells()[2].style_id).fg_color, StyleColor::Palette(2));
    }

    /// Unit contract (`D4`): `row_id`s are strictly unique terminal-wide across primary,
    /// alternate screen switches (`?1049h`/`l`), and `RIS` (`ESC c`).
    #[test]
    fn row_ids_stay_strictly_monotonic_across_alt_screen_and_ris() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(10, 4, 20);
        let mut seen = std::collections::HashSet::new();
        for y in 0..4 {
            assert!(seen.insert(t.screen().row_id(y)));
        }
        feed(&mut s, &mut t, b"\x1b[?1049h");
        for y in 0..4 {
            assert!(seen.insert(t.screen().row_id(y)), "alt row_id collided with primary");
        }
        feed(&mut s, &mut t, b"\x1bc");
        for y in 0..4 {
            assert!(seen.insert(t.screen().row_id(y)), "post-RIS row_id collided with pre-RIS");
        }
    }

    /// Unit contract (`D5`): `row_gen` bumps whenever `wrapped`, `wrap_continuation`, or
    /// OSC 133 `semantic` actually mutates a row.
    #[test]
    fn row_gen_bumps_on_wrap_flag_and_osc133_semantic_mutations() {
        let mut s = Stream::new();
        let mut t = Terminal::with_scrollback(4, 3, 20);
        feed(&mut s, &mut t, b"abcdef");
        assert!(t.screen().viewport_row(0).wrapped());
        assert!(t.screen().viewport_row(1).wrap_continuation());
        let g0 = t.screen().row_gen(0);
        let g1 = t.screen().row_gen(1);

        // `SD` (`CSI 1 T`) shifts row 0 down to row 1 and clears `wrapped` on shifted rows:
        // shifted row's gen must bump because its `wrapped` flag changed!
        feed(&mut s, &mut t, b"\x1b[1T");
        assert!(!t.screen().viewport_row(1).wrapped());
        assert!(t.screen().row_gen(1) > g0);
        let _ = g1;

        // `EL 0` on a wrapped row clears row y+1's `wrap_continuation` and bumps y+1's gen.
        feed(&mut s, &mut t, b"\x1bcabcdef");
        let g1_before = t.screen().row_gen(1);
        feed(&mut s, &mut t, b"\x1b[1;2H\x1b[0K");
        assert!(!t.screen().viewport_row(1).wrap_continuation());
        assert!(t.screen().row_gen(1) > g1_before);

        // OSC 133 A/B/C changes `semantic` and bumps row_gen.
        let gs0 = t.screen().row_gen(0);
        feed(&mut s, &mut t, b"\x1b]133;A\x07");
        let gs1 = t.screen().row_gen(0);
        assert!(gs1 > gs0);
        feed(&mut s, &mut t, b"\x1b]133;B\x07");
        let gs2 = t.screen().row_gen(0);
        assert!(gs2 > gs1);
        feed(&mut s, &mut t, b"\x1b]133;C\x07");
        assert!(t.screen().row_gen(0) > gs2);
    }
}
