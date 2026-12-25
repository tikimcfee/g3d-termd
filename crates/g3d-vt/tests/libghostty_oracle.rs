//! In-process differential oracle: `g3d-vt` (pure Rust) vs `libghostty-vt` 1.0.1 (Zig).
//!
//! Feeds identical VT byte streams into both engines in-process and compares:
//! - Grid cells: text (full codepoint / multi-codepoint UAX #29 cluster), width, full SGR style
//!   (fg/bg/underline colors + all attribute flags + underline style), and OSC 8 hyperlink URI.
//! - Cursor position and visibility.
//! - Terminal modes (DEC/ANSI), active screen, and Kitty keyboard flags.
//! - PTY query replies (`on_pty_write` vs `Terminal::take_outbound`).
//! - Scrollback row counts and contents.
//! - Resize and reflow (shrinking and growing width/height, with and without scrollback).
//! - Whole-buffer and chunk-split byte feeding.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use g3d_vt::term::page::WideTag;
use g3d_vt::term::style::{Style, StyleColor, StyleFlags, Underline};
use g3d_vt::{ActiveScreen, Mode as G3dMode, Stream, Terminal as G3dTerminal};

use libghostty_vt::Terminal as GhosttyTerminal;
use libghostty_vt::mode::Mode as VtMode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::screen::cell::{Codepoint, ContentTag, HasHyperlink, HasStyling, HasText, Wide};
use libghostty_vt::screen::{CellContentTag, CellWide, Screen as GhosttyScreen};
use libghostty_vt::style::{Style as GStyle, StyleColor as GStyleColor, Underline as GUnderline};

// ---------------------------------------------------------------------------
// Normalized comparable snapshot
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NormColor {
    Default,
    Palette(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NormUnderline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NormStyle {
    fg: NormColor,
    bg: NormColor,
    ul_color: NormColor,
    bold: bool,
    faint: bool,
    italic: bool,
    blink: bool,
    inverse: bool,
    invisible: bool,
    strikethrough: bool,
    overline: bool,
    underline: NormUnderline,
}

impl Default for NormStyle {
    fn default() -> Self {
        Self {
            fg: NormColor::Default,
            bg: NormColor::Default,
            ul_color: NormColor::Default,
            bold: false,
            faint: false,
            italic: false,
            blink: false,
            inverse: false,
            invisible: false,
            strikethrough: false,
            overline: false,
            underline: NormUnderline::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormCell {
    /// Empty string for blank/spacer-head/tail cells; full scalar or grapheme cluster otherwise.
    text: String,
    /// `0` = wide tail, `1` = narrow or spacer-head, `2` = wide head.
    width: u8,
    style: NormStyle,
    hyperlink: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NormModes {
    alt_screen: bool,
    origin: bool,
    wraparound: bool,
    cursor_visible: bool,
    reverse_wrap: bool,
    left_right_margin: bool,
    bracketed_paste: bool,
    sync_output: bool,
    grapheme_cluster: bool,
    insert: bool,
    linefeed: bool,
    kitty_flags: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormSnapshot {
    cols: u16,
    rows: u16,
    cells: Vec<Vec<NormCell>>,
    wrapped: Vec<bool>,
    cursor: (u16, u16),
    cursor_visible: bool,
    modes: NormModes,
}

// ---------------------------------------------------------------------------
// Engine wrappers
// ---------------------------------------------------------------------------

struct GhosttyHarness {
    term: GhosttyTerminal<'static, 'static>,
    rs: RenderState<'static>,
    ri: RowIterator<'static>,
    ci: CellIterator<'static>,
    pty_out: Rc<RefCell<Vec<u8>>>,
    grapheme_buf: String,
    uri_buf: Vec<u8>,
}

impl GhosttyHarness {
    fn new(cols: u16, rows: u16, scrollback_bytes: usize) -> Self {
        let mut term = GhosttyTerminal::new(cols, rows).expect("ghostty Terminal::new");
        term.set_scrollback_max_bytes(Some(scrollback_bytes)).expect("set_scrollback_max_bytes");
        term.set_kitty_image_storage_limit(0).expect("set_kitty_image_storage_limit");
        term.resize(cols, rows, 8, 16).expect("ghostty resize");
        let pty_out = Rc::new(RefCell::new(Vec::new()));
        let out_cb = pty_out.clone();
        term.on_pty_write(move |_, d| out_cb.borrow_mut().extend_from_slice(d)).expect("on_pty_write");
        Self {
            term,
            rs: RenderState::new().expect("RenderState::new"),
            ri: RowIterator::new().expect("RowIterator::new"),
            ci: CellIterator::new().expect("CellIterator::new"),
            pty_out,
            grapheme_buf: String::new(),
            uri_buf: vec![0u8; 256],
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.term.vt_write(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(cols, rows, 8, 16).expect("ghostty resize");
    }

    fn take_pty_out(&mut self) -> Vec<u8> {
        std::mem::take(&mut *self.pty_out.borrow_mut())
    }

    fn scrollback_rows(&self) -> usize {
        self.term.scrollback_rows().expect("scrollback_rows")
    }

    fn scrollback_row_text(&mut self, sb_y: usize, cols: u16) -> String {
        let mut s = String::new();
        for x in 0..cols {
            let pt = Point::Screen(Coordinate { x, y: sb_y as u32 });
            let g = self.term.grid_ref(pt).expect("grid_ref");
            let cell = g.cell().expect("cell");
            let (wide, tag, has_text, cp) =
                cell.get_multi((Wide, ContentTag, HasText, Codepoint)).expect("cell.get_multi");
            if wide == CellWide::SpacerTail {
                continue;
            }
            if wide == CellWide::SpacerHead
                || matches!(tag, CellContentTag::BgColorPalette | CellContentTag::BgColorRgb)
                || !has_text
            {
                s.push(' ');
            } else if tag == CellContentTag::CodepointGrapheme {
                let mut cps = ['\0'; 32];
                match g.graphemes(&mut cps) {
                    Ok(n) => {
                        for &ch in &cps[..n] {
                            s.push(ch);
                        }
                    }
                    Err(_) => s.push(char::from_u32(cp).unwrap_or('\u{FFFD}')),
                }
            } else {
                s.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
            }
        }
        s.trim_end().to_string()
    }

    fn read_hyperlink_from(
        term: &GhosttyTerminal<'static, 'static>,
        uri_buf: &mut Vec<u8>,
        x: u16,
        y: u16,
    ) -> Option<String> {
        let g = term.grid_ref(Point::Viewport(Coordinate { x, y: u32::from(y) })).expect("hyperlink grid_ref");
        let len = match g.hyperlink_uri(uri_buf) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(libghostty_vt::Error::OutOfSpace { required }) => {
                uri_buf.resize(required, 0);
                g.hyperlink_uri(uri_buf).expect("hyperlink_uri retry")
            }
            Err(e) => panic!("hyperlink_uri({x},{y}) failed: {e}"),
        };
        Some(std::str::from_utf8(&uri_buf[..len]).expect("hyperlink utf8").to_owned())
    }

    fn snapshot(&mut self, cols: u16, rows: u16) -> NormSnapshot {
        let snap = self.rs.update(&self.term).expect("RenderState::update");
        let cur = snap.cursor().expect("snapshot.cursor");
        let cursor_visible = cur.visible;
        let cursor = (self.term.cursor_x().expect("cursor_x"), self.term.cursor_y().expect("cursor_y"));

        let mut grid = Vec::with_capacity(usize::from(rows));
        let mut wrapped = Vec::with_capacity(usize::from(rows));
        {
            let mut rit = self.ri.update(&snap).expect("RowIterator::update");
            let mut y = 0u16;
            while let Some(row) = rit.next() {
                let raw_row = row.raw_row().expect("raw_row");
                wrapped.push(raw_row.is_wrapped().expect("is_wrapped"));
                let raw = row.cells_raw().expect("cells_raw");
                let mut cit = self.ci.update(row).expect("CellIterator::update");
                let mut row_cells: Vec<NormCell> = Vec::with_capacity(usize::from(cols));
                for (col_idx, cell) in raw.enumerate() {
                    if col_idx >= usize::from(cols) {
                        break;
                    }
                    let x = col_idx as u16;
                    let (wide, styled, tag, has_text, cp, has_link) = cell
                        .get_multi((Wide, HasStyling, ContentTag, HasText, Codepoint, HasHyperlink))
                        .expect("get_multi");

                    let norm = if wide == CellWide::SpacerTail {
                        // Ghostty leaves SpacerTail style_id = 0; normalize tail style & link from
                        // its preceding wide head, matching g3d-termd's cells.rs contract.
                        let (prev_style, prev_link) = row_cells
                            .last()
                            .filter(|c| c.width == 2)
                            .map_or_else(|| (NormStyle::default(), None), |c| (c.style, c.hyperlink.clone()));
                        NormCell { text: String::new(), width: 0, style: prev_style, hyperlink: prev_link }
                    } else {
                        if styled || tag == CellContentTag::CodepointGrapheme {
                            cit.select(x).expect("cit.select");
                        }
                        let st = if styled { cit.style().expect("cit.style") } else { GStyle::default() };
                        let style = ghostty_style(st, tag, &cell);
                        let width = match wide {
                            CellWide::Wide => 2,
                            CellWide::Narrow | CellWide::SpacerHead => 1,
                            CellWide::SpacerTail => 0,
                        };
                        let text = if wide == CellWide::SpacerHead
                            || matches!(tag, CellContentTag::BgColorPalette | CellContentTag::BgColorRgb)
                            || !has_text
                        {
                            String::new()
                        } else if tag == CellContentTag::CodepointGrapheme {
                            self.grapheme_buf.clear();
                            cit.graphemes_utf8(&mut self.grapheme_buf).expect("graphemes_utf8");
                            // Normalize single ASCII space cell identically to blank cell only if
                            // style/text matches; keep exact grapheme text here.
                            self.grapheme_buf.clone()
                        } else if cp == 0 || cp == b' ' as u32 {
                            // Space vs empty cell: in Ghostty an explicit space and an erased blank
                            // cell both render as blank with cell bg; normalize `" "` -> `""` so
                            // explicit spaces and empty cells compare purely on visual text+style.
                            String::new()
                        } else {
                            char::from_u32(cp).map(|c| c.to_string()).unwrap_or_default()
                        };
                        let hyperlink = if has_link {
                            Self::read_hyperlink_from(&self.term, &mut self.uri_buf, x, y)
                        } else {
                            None
                        };
                        NormCell { text, width, style, hyperlink }
                    };
                    row_cells.push(norm);
                }
                while row_cells.len() < usize::from(cols) {
                    row_cells.push(NormCell {
                        text: String::new(),
                        width: 1,
                        style: NormStyle::default(),
                        hyperlink: None,
                    });
                }
                grid.push(row_cells);
                y += 1;
            }
        }
        let _ = snap.clean();

        let m = |mode: VtMode| self.term.mode(mode).unwrap_or(false);
        let modes = NormModes {
            alt_screen: matches!(self.term.active_screen(), Ok(GhosttyScreen::Alternate)),
            origin: m(VtMode::ORIGIN),
            wraparound: m(VtMode::WRAPAROUND),
            cursor_visible: m(VtMode::CURSOR_VISIBLE),
            reverse_wrap: m(VtMode::REVERSE_WRAP),
            left_right_margin: m(VtMode::LEFT_RIGHT_MARGIN),
            bracketed_paste: m(VtMode::BRACKETED_PASTE),
            sync_output: m(VtMode::SYNC_OUTPUT),
            grapheme_cluster: m(VtMode::GRAPHEME_CLUSTER),
            insert: m(VtMode::INSERT),
            linefeed: m(VtMode::LINEFEED),
            kitty_flags: self.term.kitty_keyboard_flags().map(|f| f.bits()).unwrap_or(0),
        };

        NormSnapshot { cols, rows, cells: grid, wrapped, cursor, cursor_visible, modes }
    }
}

fn ghostty_color(c: GStyleColor) -> NormColor {
    match c {
        GStyleColor::None => NormColor::Default,
        GStyleColor::Palette(i) => NormColor::Palette(i.0),
        GStyleColor::Rgb(rgb) => NormColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn ghostty_style(s: GStyle, tag: CellContentTag, cell: &libghostty_vt::screen::Cell) -> NormStyle {
    let fg = ghostty_color(s.fg_color);
    let bg = match tag {
        CellContentTag::BgColorPalette => {
            cell.bg_color_palette().map_or_else(|_| ghostty_color(s.bg_color), |i| NormColor::Palette(i.0))
        }
        CellContentTag::BgColorRgb => {
            cell.bg_color_rgb().map_or_else(|_| ghostty_color(s.bg_color), |c| NormColor::Rgb(c.r, c.g, c.b))
        }
        _ => ghostty_color(s.bg_color),
    };
    let ul_color = ghostty_color(s.underline_color);
    let underline = match s.underline {
        GUnderline::None => NormUnderline::None,
        GUnderline::Single => NormUnderline::Single,
        GUnderline::Double => NormUnderline::Double,
        GUnderline::Curly => NormUnderline::Curly,
        GUnderline::Dotted => NormUnderline::Dotted,
        GUnderline::Dashed => NormUnderline::Dashed,
        _ => NormUnderline::None,
    };
    NormStyle {
        fg,
        bg,
        ul_color,
        bold: s.bold,
        faint: s.faint,
        italic: s.italic,
        blink: s.blink,
        inverse: s.inverse,
        invisible: s.invisible,
        strikethrough: s.strikethrough,
        overline: s.overline,
        underline,
    }
}

struct G3dHarness {
    term: G3dTerminal,
    stream: Stream,
}

impl G3dHarness {
    fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let term = G3dTerminal::with_scrollback(usize::from(cols), usize::from(rows), scrollback_lines);
        Self { term, stream: Stream::new() }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.stream.process(bytes, &mut self.term);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(usize::from(cols), usize::from(rows));
    }

    fn take_pty_out(&mut self) -> Vec<u8> {
        self.term.take_outbound()
    }

    fn scrollback_rows(&self) -> usize {
        self.term.screen().scrollback_len()
    }

    fn scrollback_row_text(&self, sb_y: usize, _cols: u16) -> String {
        self.term.screen().scrollback_row(sb_y).text()
    }

    fn snapshot(&self, cols: u16, rows: u16) -> NormSnapshot {
        let sc = self.term.screen();
        let mut grid = Vec::with_capacity(usize::from(rows));
        let mut wrapped = Vec::with_capacity(usize::from(rows));
        for y in 0..usize::from(rows) {
            let rv = sc.viewport_row(y);
            wrapped.push(rv.wrapped());
            let cells = rv.cells();
            let mut row_cells = Vec::with_capacity(usize::from(cols));
            for (x, &cell) in cells.iter().enumerate().take(usize::from(cols)) {
                let style = g3d_style(&rv.style(cell.style_id));
                let hyperlink = self.term.hyperlink_uri(rv.hyperlink_id(x)).map(str::to_owned);
                let norm = match cell.wide_tag() {
                    WideTag::WideTail => {
                        let (prev_style, prev_link) = row_cells
                            .last()
                            .filter(|c: &&NormCell| c.width == 2)
                            .map_or_else(|| (style, hyperlink), |c| (c.style, c.hyperlink.clone()));
                        NormCell { text: String::new(), width: 0, style: prev_style, hyperlink: prev_link }
                    }
                    WideTag::WideSpacerHead => NormCell { text: String::new(), width: 1, style, hyperlink },
                    WideTag::Narrow | WideTag::Wide => {
                        let width = cell.width();
                        let text = if let Some(cl) = rv.cluster(cell.content) {
                            cl.to_owned()
                        } else if let Some(ch) = cell.scalar() {
                            if ch == ' ' { String::new() } else { ch.to_string() }
                        } else {
                            String::new()
                        };
                        NormCell { text, width, style, hyperlink }
                    }
                };
                row_cells.push(norm);
            }
            grid.push(row_cells);
        }

        let m = &self.term.modes;
        let modes = NormModes {
            alt_screen: self.term.active == ActiveScreen::Alternate,
            origin: m.get(G3dMode::Origin),
            wraparound: m.get(G3dMode::Wraparound),
            cursor_visible: m.get(G3dMode::CursorVisible),
            reverse_wrap: m.get(G3dMode::ReverseWrap),
            left_right_margin: m.get(G3dMode::EnableLeftAndRightMargin),
            bracketed_paste: m.get(G3dMode::BracketedPaste),
            sync_output: m.get(G3dMode::SynchronizedOutput),
            grapheme_cluster: m.get(G3dMode::GraphemeCluster),
            insert: m.get(G3dMode::Insert),
            linefeed: m.get(G3dMode::Linefeed),
            kitty_flags: self.term.kitty_flags(),
        };

        NormSnapshot {
            cols,
            rows,
            cells: grid,
            wrapped,
            cursor: (sc.cursor.x as u16, sc.cursor.y as u16),
            cursor_visible: m.get(G3dMode::CursorVisible),
            modes,
        }
    }
}

fn g3d_color(c: StyleColor) -> NormColor {
    match c {
        StyleColor::None => NormColor::Default,
        StyleColor::Palette(i) => NormColor::Palette(i),
        StyleColor::Rgb(rgb) => NormColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn g3d_style(s: &Style) -> NormStyle {
    let underline = match s.flags.underline() {
        Underline::None => NormUnderline::None,
        Underline::Single => NormUnderline::Single,
        Underline::Double => NormUnderline::Double,
        Underline::Curly => NormUnderline::Curly,
        Underline::Dotted => NormUnderline::Dotted,
        Underline::Dashed => NormUnderline::Dashed,
    };
    NormStyle {
        fg: g3d_color(s.fg_color),
        bg: g3d_color(s.bg_color),
        ul_color: g3d_color(s.underline_color),
        bold: s.flags.has(StyleFlags::BOLD),
        faint: s.flags.has(StyleFlags::FAINT),
        italic: s.flags.has(StyleFlags::ITALIC),
        blink: s.flags.has(StyleFlags::BLINK),
        inverse: s.flags.has(StyleFlags::INVERSE),
        invisible: s.flags.has(StyleFlags::INVISIBLE),
        strikethrough: s.flags.has(StyleFlags::STRIKETHROUGH),
        overline: s.flags.has(StyleFlags::OVERLINE),
        underline,
    }
}

// ---------------------------------------------------------------------------
// Comparison helpers
// ---------------------------------------------------------------------------

fn diff_snapshots(a: &NormSnapshot, b: &NormSnapshot) -> Option<String> {
    diff_snapshots_with_wrap(a, b, true)
}

fn diff_snapshots_with_wrap(a: &NormSnapshot, b: &NormSnapshot, check_wrapped: bool) -> Option<String> {
    if a.cursor != b.cursor {
        return Some(format!("cursor g3d={:?} ghostty={:?}", a.cursor, b.cursor));
    }
    if a.cursor_visible != b.cursor_visible {
        return Some(format!("cursor_visible g3d={} ghostty={}", a.cursor_visible, b.cursor_visible));
    }
    if a.modes != b.modes {
        return Some(format!("modes g3d={:?} ghostty={:?}", a.modes, b.modes));
    }
    for y in 0..usize::from(a.rows) {
        if check_wrapped && a.wrapped[y] != b.wrapped[y] {
            return Some(format!("row {y} wrapped g3d={} ghostty={}", a.wrapped[y], b.wrapped[y]));
        }
        for x in 0..usize::from(a.cols) {
            let ca = &a.cells[y][x];
            let cb = &b.cells[y][x];
            if ca.text != cb.text || ca.width != cb.width {
                return Some(format!(
                    "cell({x},{y}) text/width g3d=({:?},w={}) ghostty=({:?},w={}) | row_g3d={:?} row_ghostty={:?}",
                    ca.text,
                    ca.width,
                    cb.text,
                    cb.width,
                    row_summary(&a.cells[y]),
                    row_summary(&b.cells[y])
                ));
            }
            if ca.style != cb.style {
                return Some(format!("cell({x},{y}) style ({:?}) g3d={:?} ghostty={:?}", ca.text, ca.style, cb.style));
            }
            if ca.hyperlink != cb.hyperlink {
                return Some(format!("cell({x},{y}) hyperlink g3d={:?} ghostty={:?}", ca.hyperlink, cb.hyperlink));
            }
        }
    }
    None
}

fn row_summary(cells: &[NormCell]) -> String {
    let mut s = String::new();
    for c in cells {
        if c.width == 0 {
            continue;
        }
        if c.text.is_empty() {
            s.push(' ');
        } else {
            s.push_str(&c.text);
        }
    }
    s.trim_end().to_string()
}

fn diff_stream(cols: u16, rows: u16, bytes: &[u8]) -> Option<String> {
    let mut g3d = G3dHarness::new(cols, rows, 0);
    let mut gh = GhosttyHarness::new(cols, rows, 0);
    g3d.feed(bytes);
    gh.feed(bytes);
    diff_snapshots(&g3d.snapshot(cols, rows), &gh.snapshot(cols, rows))
}

// ---------------------------------------------------------------------------
// Deterministic RNG & stream generator
// ---------------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next_u32(&mut self, bound: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 33) as u32) % bound
    }
}

fn gen_stream(r: &mut Rng, ops: u32, only: Option<u32>) -> (Vec<u8>, Vec<&'static str>) {
    let mut b = String::new();
    let mut kinds = Vec::new();
    for _ in 0..ops {
        let mut k = r.next_u32(23);
        if let Some(o) = only
            && k > 7
        {
            k = if r.next_u32(2) == 0 { o } else { r.next_u32(8) };
        }
        let (p, q) = (r.next_u32(14), r.next_u32(44));
        let name = match k {
            0..=5 => {
                for _ in 0..(1 + r.next_u32(30)) {
                    b.push((b'a' + r.next_u32(26) as u8) as char);
                }
                "text"
            }
            6 => {
                b.push_str("\r\n");
                "crlf"
            }
            7 => {
                let _ = write!(b, "\x1b[{p};{q}H");
                "cup"
            }
            8 => {
                let sgr = [
                    "0",
                    "1",
                    "2",
                    "3",
                    "4",
                    "4:3",
                    "4:5",
                    "5",
                    "7",
                    "8",
                    "9",
                    "22",
                    "23",
                    "24",
                    "27",
                    "31",
                    "42",
                    "53",
                    "55",
                    "91",
                    "38;5;208",
                    "48;2;12;34;56",
                    "58;5;196",
                    "59",
                ][r.next_u32(24) as usize];
                let _ = write!(b, "\x1b[{sgr}m");
                "sgr"
            }
            9 => {
                let _ = write!(b, "\x1b[{}K", r.next_u32(3));
                "el"
            }
            10 => {
                let _ = write!(b, "\x1b[{}J", r.next_u32(3));
                "ed"
            }
            11 => {
                let _ = write!(b, "\x1b[{}{}", 1 + r.next_u32(4), ['A', 'B', 'C', 'D'][r.next_u32(4) as usize]);
                "cuu-d"
            }
            12 => {
                let _ = write!(b, "\x1b[{}{}", 1 + r.next_u32(4), ['L', 'M', '@', 'P', 'X'][r.next_u32(5) as usize]);
                "il-dl-ich-dch-ech"
            }
            13 => {
                let _ = write!(b, "\x1b[{}{}", 1 + r.next_u32(3), ['S', 'T'][r.next_u32(2) as usize]);
                "su-sd"
            }
            14 => {
                let (t, bt) = (1 + r.next_u32(6), 6 + r.next_u32(7));
                let _ = write!(b, "\x1b[{t};{bt}r");
                "decstbm"
            }
            15 => {
                b.push_str(
                    ["日本", "한", "中文字", "👍", "é", "e\u{301}", "🇯🇵", "👨\u{200d}👩"][r.next_u32(8) as usize],
                );
                "wide-cluster"
            }
            16 => {
                b.push_str(["\t", "\x08", "\x1bM", "\x1bD", "\x1bE", "\x1b7", "\x1b8"][r.next_u32(7) as usize]);
                "c0-esc"
            }
            17 => {
                let _ = write!(
                    b,
                    "\x1b[?{}{}",
                    [6, 7, 25, 1049, 2027, 69][r.next_u32(6) as usize],
                    ['h', 'l'][r.next_u32(2) as usize]
                );
                "decset"
            }
            18 => {
                let _ = write!(b, "\x1b[{}b", 1 + r.next_u32(8));
                "rep"
            }
            19 => {
                let _ = write!(b, "\x1b[{}{}", 1 + r.next_u32(3), ['I', 'Z', 'G', 'd'][r.next_u32(4) as usize]);
                "cht-cbt-cha-vpa"
            }
            20 => {
                let (l, rr) = (1 + r.next_u32(10), 20 + r.next_u32(21));
                let _ = write!(b, "\x1b[{l};{rr}s");
                "decslrm"
            }
            21 => {
                b.push_str(["\x1b[4h", "\x1b[4l", "\x1b(0", "\x1b(B", "\x1b[!p"][r.next_u32(5) as usize]);
                "irm-charset-decstr"
            }
            _ => {
                let link =
                    ["\x1b]8;;https://example.com/a\x07", "\x1b]8;id=k1;https://example.com/b\x1b\\", "\x1b]8;;\x07"]
                        [r.next_u32(3) as usize];
                b.push_str(link);
                "osc8-link"
            }
        };
        kinds.push(name);
    }
    (b.into_bytes(), kinds)
}

fn fixture_paths() -> Vec<(PathBuf, u16, u16)> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut out = Vec::new();
    for (sub, cols, rows) in [("vt-conf", 40u16, 12u16), ("wall-replay", 80u16, 24u16)] {
        let mut ps: Vec<_> = std::fs::read_dir(base.join(sub))
            .expect("read fixtures dir")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "vt"))
            .collect();
        ps.sort();
        for p in ps {
            out.push((p, cols, rows));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Differential Oracle Tests (one promise per test)
// ---------------------------------------------------------------------------

/// Differential oracle: all 39 curated fixtures (`vt-conf` + `wall-replay`) match `libghostty-vt`
/// on every cell's text, width, SGR style, OSC 8 hyperlink, cursor position/visibility, and modes.
#[test]
fn fixtures_match_libghostty_cells_styles_cursor_and_modes() {
    let fx = fixture_paths();
    assert_eq!(fx.len(), 39, "expected 29 vt-conf + 10 wall-replay fixtures");
    let mut failures = Vec::new();
    for (p, cols, rows) in &fx {
        let bytes = std::fs::read(p).expect("read fixture");
        if let Some(d) = diff_stream(*cols, *rows, &bytes) {
            failures.push(format!("{}: {d}", p.file_name().unwrap().to_string_lossy()));
        }
    }
    assert!(
        failures.is_empty(),
        "{}/{} fixtures diverged from libghostty:\n{}",
        failures.len(),
        fx.len(),
        failures.join("\n")
    );
}

/// Differential oracle: 20,000 random streams mixing all 23 VT op families produce zero mismatches
/// against `libghostty-vt` on cell text, width, styles, hyperlinks, wrapped flags, cursor, and modes.
#[test]
fn random_streams_20k_match_libghostty_across_all_op_families() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let total = 20_000usize;
    let mut mismatches = Vec::new();
    for idx in 0..total {
        let (bytes, _) = gen_stream(&mut rng, 40, None);
        if let Some(d) = diff_stream(40, 12, &bytes) {
            if mismatches.len() < 12 {
                mismatches.push(format!("stream #{idx}: {d}\n  bytes: {:?}", String::from_utf8_lossy(&bytes)));
            } else {
                mismatches.push(String::new());
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{}/{total} random streams diverged from libghostty (showing up to 12):\n{}",
        mismatches.len(),
        mismatches.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
    );
}

/// Differential oracle: targeted per-family sweeps (each op family isolated with text/CRLF/CUP)
/// produce zero mismatches against `libghostty-vt`.
#[test]
fn per_family_targeted_sweeps_match_libghostty() {
    let mut failures = Vec::new();
    for only in 8..23u32 {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03 + u64::from(only));
        let mut bad = 0u32;
        let mut first = String::new();
        for _ in 0..1_000 {
            let (bytes, _) = gen_stream(&mut rng, 40, Some(only));
            if let Some(d) = diff_stream(40, 12, &bytes) {
                bad += 1;
                if first.is_empty() {
                    first = format!("{d} <= {:?}", String::from_utf8_lossy(&bytes));
                }
            }
        }
        if bad > 0 {
            let (_, ks) = gen_stream(&mut Rng(1), 400, Some(only));
            let name = ks.into_iter().find(|k| !["text", "crlf", "cup"].contains(k)).unwrap_or("unknown");
            failures.push(format!("family {only} ({name}): {bad}/1000 mismatches; first: {first}"));
        }
    }
    assert!(failures.is_empty(), "per-family mismatches:\n{}", failures.join("\n"));
}

/// Differential oracle: splitting VT streams across arbitrary chunk boundaries (1, 2, 3, 5, 7, 13
/// bytes) produces identical snapshots in `g3d-vt` and matches `libghostty-vt`.
#[test]
fn chunked_byte_feeding_matches_libghostty_and_whole_feed() {
    let mut rng = Rng(0xA5A5_5A5A_1234_5678);
    for case in 0..200usize {
        let (bytes, _) = gen_stream(&mut rng, 35, None);
        let chunk_sz = [1usize, 2, 3, 5, 7, 13][case % 6];

        let mut g3d_whole = G3dHarness::new(40, 12, 0);
        g3d_whole.feed(&bytes);

        let mut g3d_chunked = G3dHarness::new(40, 12, 0);
        let mut gh_chunked = GhosttyHarness::new(40, 12, 0);
        for chunk in bytes.chunks(chunk_sz) {
            g3d_chunked.feed(chunk);
            gh_chunked.feed(chunk);
        }

        let snap_whole = g3d_whole.snapshot(40, 12);
        let snap_chunk = g3d_chunked.snapshot(40, 12);
        let snap_gh = gh_chunked.snapshot(40, 12);
        assert_eq!(
            diff_snapshots(&snap_whole, &snap_chunk),
            None,
            "case #{case} (chunk={chunk_sz}): g3d-vt chunked != whole"
        );
        assert_eq!(
            diff_snapshots(&snap_chunk, &snap_gh),
            None,
            "case #{case} (chunk={chunk_sz}): g3d-vt chunked != ghostty"
        );
    }
}

/// Differential oracle: standard PTY query replies (DSR, CPR/DECXCPR with/without DECOM, DECRQM
/// for DEC and ANSI modes, Kitty keyboard query, and DECRQSS including hostile newline payloads)
/// match `libghostty-vt` byte-for-byte.
#[test]
fn pty_queries_replies_match_libghostty() {
    let cases: &[(&str, &[u8])] = &[
        ("dsr-status", b"\x1b[5n"),
        ("cpr-origin-off", b"\x1b[4;9H\x1b[6n"),
        ("cpr-origin-on", b"\x1b[3;10r\x1b[?6h\x1b[2;5H\x1b[6n"),
        ("decxcpr-origin-off", b"\x1b[4;9H\x1b[?6n"),
        ("decxcpr-origin-on", b"\x1b[3;10r\x1b[?6h\x1b[2;5H\x1b[?6n"),
        ("decrqm-wraparound-default", b"\x1b[?7$p"),
        ("decrqm-origin-reset-then-set", b"\x1b[?6$p\x1b[?6h\x1b[?6$p"),
        ("decrqm-alt-screen-1049", b"\x1b[?1049$p\x1b[?1049h\x1b[?1049$p\x1b[?1049l\x1b[?1049$p"),
        ("decrqm-alt-screen-47-1047", b"\x1b[?47h\x1b[?47$p\x1b[?47l\x1b[?47$p\x1b[?1047h\x1b[?1047$p"),
        ("decrqm-grapheme-2027", b"\x1b[?2027$p\x1b[?2027h\x1b[?2027$p"),
        ("decrqm-margins-69", b"\x1b[?69$p\x1b[?69h\x1b[?69$p"),
        ("decrqm-sync-2026", b"\x1b[?2026$p\x1b[?2026h\x1b[?2026$p"),
        ("decrqm-ansi-irm", b"\x1b[4$p\x1b[4h\x1b[4$p"),
        ("decrqm-ansi-lnm", b"\x1b[20$p\x1b[20h\x1b[20$p"),
        ("decrqm-unknown-dec", b"\x1b[?9999$p"),
        ("kitty-keyboard-push-pop-set-query", b"\x1b[?u\x1b[>5u\x1b[?u\x1b[=3;2u\x1b[?u\x1b[<1u\x1b[?u"),
        ("decrqss-sgr-default", b"\x1bP$qm\x1b\\"),
        ("decrqss-sgr-styled", b"\x1b[1;3;4:3;38;2;12;34;56;48;5;208m\x1bP$qm\x1b\\"),
        ("decrqss-decstbm", b"\x1b[2;9r\x1bP$qr\x1b\\"),
        ("decrqss-decslrm-off-and-on", b"\x1bP$qs\x1b\\\x1b[?69h\x1b[3;20s\x1bP$qs\x1b\\"),
        ("decrqss-decscusr", b"\x1b[5 q\x1bP$q q\x1b\\"),
        ("decrqss-unknown-2byte", b"\x1bP$q!!\x1b\\"),
        ("decrqss-hostile-newline-ignored", b"\x1bP$q\nid\n\x1b\\"),
    ];
    for &(label, seq) in cases {
        let mut g3d = G3dHarness::new(40, 12, 0);
        let mut gh = GhosttyHarness::new(40, 12, 0);
        g3d.feed(seq);
        gh.feed(seq);
        let got = g3d.take_pty_out();
        let exp = gh.take_pty_out();
        assert_eq!(
            got,
            exp,
            "PTY reply mismatch on {label}: g3d={:?} ghostty={:?}",
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(&exp),
        );
    }
}

/// Differential oracle: scrollback accumulation and resize/reflow (narrowing and widening,
/// with and without wide chars and scrollback) match `libghostty-vt`.
#[test]
fn scrollback_and_resize_reflow_match_libghostty() {
    let mut stream = String::new();
    for i in 0..35u32 {
        let _ = write!(
            stream,
            "\x1b[3{}mL{i:02}\x1b[0m: alpha-beta-gamma-delta-epsilon-{i:02} 日本語 end\r\n",
            1 + (i % 6)
        );
    }
    let bytes = stream.into_bytes();

    let mut g3d = G3dHarness::new(40, 12, 10_000);
    let mut gh = GhosttyHarness::new(40, 12, 10_000_000);
    g3d.feed(&bytes);
    gh.feed(&bytes);

    let check_state = |tag: &str, cols: u16, rows: u16, g3d: &mut G3dHarness, gh: &mut GhosttyHarness| {
        let d = diff_snapshots(&g3d.snapshot(cols, rows), &gh.snapshot(cols, rows));
        assert_eq!(d, None, "{tag}: visible grid diverged: {d:?}");
        let sb_g3d = g3d.scrollback_rows();
        let sb_gh = gh.scrollback_rows();
        assert_eq!(sb_g3d, sb_gh, "{tag}: scrollback row count g3d={sb_g3d} ghostty={sb_gh}");
        for y in 0..sb_g3d {
            let a = g3d.scrollback_row_text(y, cols);
            let b = gh.scrollback_row_text(y, cols);
            assert_eq!(a, b, "{tag}: scrollback row {y} g3d={a:?} ghostty={b:?}");
        }
    };

    check_state("initial-40x12", 40, 12, &mut g3d, &mut gh);

    for &(c, r, tag) in &[(24u16, 8u16, "shrink-24x8"), (60u16, 16u16, "grow-60x16"), (40u16, 12u16, "restore-40x12")] {
        g3d.resize(c, r);
        gh.resize(c, r);
        check_state(tag, c, r, &mut g3d, &mut gh);
    }
}

/// Differential oracle: 400 randomized multi-step resize/reflow sequences with mid-screen cursor
/// movement (`CUP`/`CUU`/`CUD`), erases (`EL`/`ED`/`ECH`/`DCH`), saved cursor (`DECSC`/`DECRC`),
/// `DECAWM` off (`?7l`), alternate screen (`?1049h`), wide chars, styles, and links match
/// `libghostty-vt`.
#[test]
fn random_resize_and_reflow_sequences_match_libghostty() {
    let mut rng = Rng(0xCAFE_BABE_1337_4242);
    let mut failures = Vec::new();
    for case in 0..400usize {
        let mut g3d = G3dHarness::new(40, 12, 10_000);
        let mut gh = GhosttyHarness::new(40, 12, 10_000_000);

        // Mix primary-reflow, ?7l (no-reflow primary), and ?1049h (alternate screen).
        let mut stream = String::new();
        let mode_variant = case % 10;
        if mode_variant == 8 {
            stream.push_str("\x1b[?7l");
        } else if mode_variant == 9 {
            stream.push_str("\x1b[?1049h");
        }
        let mut saved_used = false;
        for _ in 0..30 {
            match rng.next_u32(13) {
                0..=3 => {
                    let len = 5 + rng.next_u32(55);
                    for _ in 0..len {
                        stream.push((b'a' + rng.next_u32(26) as u8) as char);
                    }
                    if rng.next_u32(3) != 0 {
                        stream.push_str("\r\n");
                    }
                }
                4 => {
                    let sgr = ["0", "1", "31", "42", "38;5;208", "4:3"][rng.next_u32(6) as usize];
                    let _ = write!(stream, "\x1b[{sgr}m");
                }
                5 => {
                    stream.push_str(["日本", "한글", "👍", "中文字", "e\u{301}"][rng.next_u32(5) as usize]);
                }
                6 => {
                    let link = ["\x1b]8;;https://example.com/r\x07", "\x1b]8;;\x07"][rng.next_u32(2) as usize];
                    stream.push_str(link);
                }
                7 => {
                    let (r, c) = (1 + rng.next_u32(12), 1 + rng.next_u32(40));
                    let _ = write!(stream, "\x1b[{r};{c}H");
                }
                8 => {
                    let _ = write!(stream, "\x1b[{}{}", 1 + rng.next_u32(4), ['A', 'B'][rng.next_u32(2) as usize]);
                }
                9 => {
                    let _ = write!(stream, "\x1b[{}K", rng.next_u32(3));
                }
                10 => {
                    let _ = write!(stream, "\x1b[{}J", rng.next_u32(3));
                }
                11 => {
                    let _ = write!(stream, "\x1b[{}{}", 1 + rng.next_u32(4), ['X', 'P'][rng.next_u32(2) as usize]);
                }
                _ => {
                    stream.push_str("\x1b7");
                    saved_used = true;
                }
            }
        }
        g3d.feed(stream.as_bytes());
        gh.feed(stream.as_bytes());

        // Apply 3 random resizes (narrowing, widening, height changes).
        for step in 0..3 {
            let cols = [14u16, 23, 31, 40, 55, 72][rng.next_u32(6) as usize];
            let rows = [5u16, 8, 12, 18][rng.next_u32(4) as usize];
            g3d.resize(cols, rows);
            gh.resize(cols, rows);

            // On alternate-screen no-reflow column grow (`v=9`), Ghostty's
            // `PageList.resizeWithoutReflowGrowCols` preserves `row.wrap` when `cols <= page.capacity.cols`
            // (fast path) and clears it when reallocating a wider page (`clonePartialRowFrom`).
            // `g3d-vt` consistently clears `wrapped` on non-reflow widen, so skip `wrapped` on
            // post-resize alt-screen checks while still checking cells, styles, links, cursor,
            // modes, scrollback, and DECRC.
            let check_wrapped = mode_variant != 9;
            if let Some(d) =
                diff_snapshots_with_wrap(&g3d.snapshot(cols, rows), &gh.snapshot(cols, rows), check_wrapped)
            {
                failures.push(format!(
                    "case #{case} (v={mode_variant}) step {step} ({cols}x{rows}): {d}\n  stream: {stream:?}"
                ));
                break;
            }
            let sb_g3d = g3d.scrollback_rows();
            let sb_gh = gh.scrollback_rows();
            if sb_g3d != sb_gh {
                failures.push(format!(
                    "case #{case} (v={mode_variant}) step {step} ({cols}x{rows}): scrollback rows g3d={sb_g3d} ghostty={sb_gh}\n  stream: {stream:?}"
                ));
                break;
            }
            if step == 2 && saved_used {
                g3d.feed(b"\x1b8");
                gh.feed(b"\x1b8");
                if let Some(d) =
                    diff_snapshots_with_wrap(&g3d.snapshot(cols, rows), &gh.snapshot(cols, rows), check_wrapped)
                {
                    failures.push(format!(
                        "case #{case} (v={mode_variant}) post-DECRC ({cols}x{rows}): {d}\n  stream: {stream:?}"
                    ));
                    break;
                }
            }
        }
        if failures.len() >= 10 {
            break;
        }
    }
    assert!(failures.is_empty(), "random resize/reflow mismatches:\n{}", failures.join("\n"));

    // Also verify `R1` (`max_scrollback = 0` primary reflow shrinking both cols & rows) and
    // `R2` (cursor scrolled off top while `pending_wrap` is set -> advances to `(1, 0)`).
    {
        let mut g3d = G3dHarness::new(40, 6, 0);
        let mut gh = GhosttyHarness::new(40, 6, 0);
        let payload = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDE\r\n";
        g3d.feed(payload);
        gh.feed(payload);
        g3d.resize(7, 2);
        gh.resize(7, 2);
        assert_eq!(
            diff_snapshots(&g3d.snapshot(7, 2), &gh.snapshot(7, 2)),
            None,
            "R1: sb=0 primary shrink cols+rows diverged from libghostty"
        );
    }
    {
        let mut g3d = G3dHarness::new(40, 12, 10_000);
        let mut gh = GhosttyHarness::new(40, 12, 10_000_000);
        let mut payload = String::new();
        for i in 0..12 {
            let _ = write!(payload, "line{i:02}\r\n");
        }
        payload.push_str("\x1b[4;1H");
        for _ in 0..40 {
            payload.push('X');
        }
        g3d.feed(payload.as_bytes());
        gh.feed(payload.as_bytes());
        g3d.resize(40, 5);
        gh.resize(40, 5);
        assert_eq!(
            diff_snapshots(&g3d.snapshot(40, 5), &gh.snapshot(40, 5)),
            None,
            "R2: off-top cursor with pending_wrap diverged from libghostty"
        );
    }
}

/// Differential oracle (`D1`): scrollback-enabled streams mixing `DL`, `IL`, `SU`, `SD`,
/// `DECSTBM`, `CUP`, `EL`, `ED`, and wide chars match `libghostty-vt` across BOTH the
/// active viewport AND every scrollback history row's text (and keep all `row_id`s unique).
#[test]
fn scrollback_streams_with_dl_il_su_sd_and_decstbm_match_libghostty() {
    let mut rng = Rng(0xD1D1_5C01_1BAC_0001);
    let mut failures = Vec::new();
    for case in 0..1_000usize {
        let mut s = String::new();
        for _ in 0..35 {
            match rng.next_u32(14) {
                0..=3 => {
                    for _ in 0..(4 + rng.next_u32(36)) {
                        s.push((b'a' + rng.next_u32(26) as u8) as char);
                    }
                    s.push_str("\r\n");
                }
                4 => {
                    let _ = write!(s, "\x1b[{};{}H", 1 + rng.next_u32(12), 1 + rng.next_u32(40));
                }
                5 => {
                    let _ = write!(s, "\x1b[{}M", 1 + rng.next_u32(4));
                }
                6 => {
                    let _ = write!(s, "\x1b[{}L", 1 + rng.next_u32(4));
                }
                7 => {
                    let _ = write!(s, "\x1b[{}S", 1 + rng.next_u32(3));
                }
                8 => {
                    let _ = write!(s, "\x1b[{}T", 1 + rng.next_u32(3));
                }
                9 => {
                    let t = 1 + rng.next_u32(5);
                    let b = 6 + rng.next_u32(7);
                    let _ = write!(s, "\x1b[{t};{b}r");
                }
                10 => {
                    let _ = write!(s, "\x1b[{}K", rng.next_u32(3));
                }
                11 => {
                    let _ = write!(s, "\x1b[{}J", rng.next_u32(3));
                }
                12 => {
                    s.push_str(["日本", "👍", "한글"][rng.next_u32(3) as usize]);
                }
                _ => {
                    let _ = write!(s, "\x1b[{}m", [0, 1, 31, 42][rng.next_u32(4) as usize]);
                }
            }
        }

        let mut g3d = G3dHarness::new(40, 12, 10_000);
        let mut gh = GhosttyHarness::new(40, 12, 10_000_000);
        g3d.feed(s.as_bytes());
        gh.feed(s.as_bytes());

        if let Some(d) = diff_snapshots(&g3d.snapshot(40, 12), &gh.snapshot(40, 12)) {
            failures.push(format!("case #{case} viewport: {d}\n  stream: {s:?}"));
            if failures.len() >= 8 {
                break;
            }
            continue;
        }
        let sb_g3d = g3d.scrollback_rows();
        let sb_gh = gh.scrollback_rows();
        if sb_g3d != sb_gh {
            failures.push(format!("case #{case} scrollback count g3d={sb_g3d} ghostty={sb_gh}\n  stream: {s:?}"));
            if failures.len() >= 8 {
                break;
            }
            continue;
        }
        for y in 0..sb_g3d {
            let a = g3d.scrollback_row_text(y, 40);
            let b = gh.scrollback_row_text(y, 40);
            if a != b {
                failures.push(format!("case #{case} scrollback row {y}: g3d={a:?} ghostty={b:?}\n  stream: {s:?}"));
                break;
            }
        }
        let mut ids = std::collections::HashSet::with_capacity(g3d.term.primary.total_rows());
        for y in 0..g3d.term.primary.total_rows() {
            let rid = g3d.term.primary.screen_row(y).row_id();
            assert!(ids.insert(rid), "case #{case}: duplicate row_id {rid} across scrollback + active");
        }
        if failures.len() >= 8 {
            break;
        }
    }
    assert!(failures.is_empty(), "scrollback DL/IL/SU/SD/DECSTBM mismatches:\n{}", failures.join("\n"));
}

/// Differential oracle: extended modes (`?45`/`?1045` reverse wrap, `?47`/`?1047`/`?1048`/`?1049`,
/// `XTSAVE`/`XTRESTORE`, ANSI LNM `20`, `HTS`/`TBC`, `DECALN`, `CNL`/`CPL`, `SO`/`SI`, `RIS`)
/// match `libghostty-vt`.
#[test]
fn extended_modes_tabstops_reverse_wrap_and_alt_screens_match_libghostty() {
    let mut rng = Rng(0xFEED_FACE_DEAD_BEEF);
    let mut failures = Vec::new();
    for case in 0..2_000usize {
        let mut s = String::new();
        for _ in 0..35 {
            match rng.next_u32(18) {
                0..=3 => {
                    for _ in 0..(1 + rng.next_u32(25)) {
                        s.push((b'a' + rng.next_u32(26) as u8) as char);
                    }
                }
                4 => s.push_str("\r\n"),
                5 => {
                    s.push_str(["\x08", "\x08\x08\x08", "\t", "\x1bH", "\x1b[0g", "\x1b[3g"][rng.next_u32(6) as usize])
                }
                6 => {
                    let _ = write!(
                        s,
                        "\x1b[{}{}",
                        1 + rng.next_u32(4),
                        ['E', 'F', 'a', 'e', '`'][rng.next_u32(5) as usize]
                    );
                }
                7 => {
                    let m = [5, 6, 7, 45, 47, 69, 1045, 1047, 1048, 1049, 2004, 2026][rng.next_u32(12) as usize];
                    let act = ['h', 'l', 's', 'r'][rng.next_u32(4) as usize];
                    let _ = write!(s, "\x1b[?{m}{act}");
                }
                8 => {
                    let act = ['h', 'l'][rng.next_u32(2) as usize];
                    let _ = write!(s, "\x1b[20{act}");
                }
                9 => s.push_str(
                    ["\x1b(0", "\x1b(B", "\x1b)0", "\x1b)B", "\x0e", "\x0f", "\x1bN", "\x1bO"]
                        [rng.next_u32(8) as usize],
                ),
                10 => s.push_str("\x1b#8"), // DECALN
                11 => {
                    let _ = write!(s, "\x1b[{};{}H", rng.next_u32(14), rng.next_u32(44));
                }
                12 => {
                    let _ = write!(s, "\x1b[{};{}r", 1 + rng.next_u32(6), 6 + rng.next_u32(7));
                }
                13 => {
                    let _ = write!(s, "\x1b[{};{}s", 1 + rng.next_u32(10), 20 + rng.next_u32(21));
                }
                14 => {
                    let _ = write!(s, "\x1b[{}D", 1 + rng.next_u32(8));
                }
                15 => s.push_str(["\x1b7", "\x1b8", "\x1b[!p", "\x1bc"][rng.next_u32(4) as usize]),
                16 => s.push_str(["\x1b[>1u", "\x1b[>5u", "\x1b[=3;2u", "\x1b[<1u"][rng.next_u32(4) as usize]),
                _ => {
                    let _ = write!(s, "\x1b[{}J", rng.next_u32(4));
                }
            }
        }
        if let Some(d) = diff_stream(40, 12, s.as_bytes()) {
            failures.push(format!("case #{case}: {d}\n  bytes: {s:?}"));
            if failures.len() >= 10 {
                break;
            }
        }
    }
    assert!(failures.is_empty(), "extended mode/control mismatches:\n{}", failures.join("\n"));
}

/// Differential oracle: wide characters, combining marks, variation selectors, skin-tone
/// modifiers, ZWJ emoji sequences, regional indicators, and Hangul Jamo under both mode 2027
/// off and mode 2027 on match `libghostty-vt`.
#[test]
fn wide_grapheme_and_unicode_clusters_match_libghostty() {
    let samples: &[(&str, &str)] = &[
        ("combining-ascii-2027-off", "a\u{0301} e\u{0301}\u{0308} n\u{0303} x\u{0300}\u{0323}"),
        ("combining-ascii-2027-on", "\x1b[?2027ha\u{0301} e\u{0301}\u{0308} n\u{0303} x\u{0300}\u{0323}"),
        ("vs16-ascii-2027-off", "1\u{FE0F}\u{20E3} #\u{FE0F}\u{20E3} *\u{FE0F}\u{20E3}"),
        ("vs16-ascii-2027-on", "\x1b[?2027h1\u{FE0F}\u{20E3} #\u{FE0F}\u{20E3} *\u{FE0F}\u{20E3}"),
        ("emoji-skin-zwj-2027-on", "\x1b[?2027h👍\u{1F3FD} 👨\u{200D}👩\u{200D}👧\u{200D}👦 👩\u{200D}🔬 🇯🇵 🇺🇸"),
        ("emoji-skin-zwj-2027-off", "👍\u{1F3FD} 👨\u{200D}👩\u{200D}👧\u{200D}👦 🇯🇵"),
        ("hangul-jamo-2027-on", "\x1b[?2027h\u{1100}\u{1161}\u{11A8} 한글"),
        ("wide-margin-wrap-and-split", "\x1b[?2027h\x1b[1;39H🇯🇵\x1b[2;1H\x1b[1C\x1b[1@X\x1b[1;38H\x1b[2X"),
    ];
    let mut failures = Vec::new();
    for &(label, text) in samples {
        if let Some(d) = diff_stream(40, 12, text.as_bytes()) {
            failures.push(format!("{label}: {d}"));
        }
    }
    assert!(failures.is_empty(), "unicode/cluster mismatches:\n{}", failures.join("\n"));
}

/// Diagnostic triage report (run with `-- --ignored --nocapture`) printing per-family mismatch
/// counts and first failing examples across fixtures, random streams, replies, and reflow.
#[test]
#[ignore]
fn triage_report() {
    println!("=== 1. FIXTURES (39) ===");
    let fx = fixture_paths();
    let mut fx_bad = 0;
    for (p, cols, rows) in &fx {
        let bytes = std::fs::read(p).expect("read fixture");
        if let Some(d) = diff_stream(*cols, *rows, &bytes) {
            fx_bad += 1;
            println!("  MISMATCH {}: {d}", p.file_name().unwrap().to_string_lossy());
        }
    }
    println!("  summary: {}/{} equal", fx.len() - fx_bad, fx.len());

    println!("=== 2. PER-FAMILY SWEEP (1000 each) ===");
    for only in 8..23u32 {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03 + u64::from(only));
        let mut bad = 0u32;
        let mut ex = String::new();
        for _ in 0..1_000 {
            let (bytes, _) = gen_stream(&mut rng, 40, Some(only));
            if let Some(d) = diff_stream(40, 12, &bytes) {
                bad += 1;
                if ex.is_empty() {
                    ex = format!("{d} <= {:?}", String::from_utf8_lossy(&bytes));
                }
            }
        }
        let (_, ks) = gen_stream(&mut Rng(1), 400, Some(only));
        let name = ks.into_iter().find(|k| !["text", "crlf", "cup"].contains(k)).unwrap_or("?");
        println!("  [{only:2}] {name:<20} {bad:>4}/1000  {}", ex.chars().take(240).collect::<String>());
    }

    println!("=== 3. MIXED RANDOM (5000) ===");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut bad = 0u32;
    let mut by_kind: BTreeMap<&str, u32> = BTreeMap::new();
    for _ in 0..5_000 {
        let (bytes, kinds) = gen_stream(&mut rng, 40, None);
        if diff_stream(40, 12, &bytes).is_some() {
            bad += 1;
            let mut ks = kinds;
            ks.sort();
            ks.dedup();
            for k in ks {
                *by_kind.entry(k).or_default() += 1;
            }
        }
    }
    println!("  mixed equal: {}/5000; op presence in failing: {by_kind:?}", 5_000 - bad);
}
