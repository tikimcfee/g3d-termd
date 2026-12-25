//! Pure-Rust VT and Plain text formatter over [`crate::RowView`] (`S6`).
//!
//! Renders any contiguous range of screen rows (`0..total_rows`) as plain text or
//! VT escape sequences, optionally appending terminal state restoration (`Extras`:
//! alternate screen, modes, margins, tabstops, charsets, Kitty keyboard stack,
//! `modifyOtherKeys`, cursor position/shape, SGR pen, active OSC 8 hyperlink,
//! and OSC 7 working directory).

use std::fmt::Write as _;

use crate::term::charsets::{Charset, Slot};
use crate::term::modes::{ALL_MODES, Mode, mode_entry};
use crate::term::page::{RowView, WideTag};
use crate::term::screen::CursorStyle;
use crate::term::style::{Style, StyleColor, StyleFlags, Underline};
use crate::term::tabstops::TABSTOP_INTERVAL;
use crate::term::terminal::{ActiveScreen, Terminal};

/// Output format for [`format_rows`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatKind {
    Plain,
    Vt,
}

/// Optional terminal-state suffix emitted after the grid rows in [`FormatKind::Vt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FormatExtras {
    pub screen_alt: bool,
    pub modes: bool,
    pub margins: bool,
    pub tabstops: bool,
    pub charsets: bool,
    pub keyboard: bool,
    pub cursor: bool,
    pub pen: bool,
    pub hyperlink: bool,
    pub pwd: bool,
}

impl FormatExtras {
    pub const NONE: Self = Self {
        screen_alt: false,
        modes: false,
        margins: false,
        tabstops: false,
        charsets: false,
        keyboard: false,
        cursor: false,
        pen: false,
        hyperlink: false,
        pwd: false,
    };

    pub const ALL: Self = Self {
        screen_alt: true,
        modes: true,
        margins: true,
        tabstops: true,
        charsets: true,
        keyboard: true,
        cursor: true,
        pen: true,
        hyperlink: true,
        pwd: true,
    };
}

/// Options controlling [`format_rows`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    pub kind: FormatKind,
    pub trim: bool,
    pub unwrap: bool,
    pub extras: FormatExtras,
}

impl FormatOptions {
    pub const fn plain(trim: bool, unwrap: bool) -> Self {
        Self { kind: FormatKind::Plain, trim, unwrap, extras: FormatExtras::NONE }
    }

    pub const fn vt(trim: bool, unwrap: bool, extras: FormatExtras) -> Self {
        Self { kind: FormatKind::Vt, trim, unwrap, extras }
    }
}

/// Format screen rows `start_y..=end_y` (clamped to `0..screen.total_rows()`) of `term`'s active
/// screen into plain text or VT bytes.
pub fn format_rows(term: &Terminal, start_y: usize, end_y: usize, opts: FormatOptions) -> Vec<u8> {
    let screen = term.screen();
    let total = screen.total_rows();
    if total == 0 || start_y >= total || start_y > end_y {
        return Vec::new();
    }
    let end_y = end_y.min(total - 1);
    let mut out = String::with_capacity((end_y - start_y + 1) * screen.cols);

    // When formatting VT with `screen_alt`, enter alternate screen before printing its rows so
    // the rows land on the viewer's alternate screen.
    if opts.kind == FormatKind::Vt && opts.extras.screen_alt && term.active == ActiveScreen::Alternate {
        out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
    }
    // Emit mode 2027 (grapheme clustering) BEFORE row content so multi-codepoint ZWJ clusters
    // printed during replay occupy the same width and never spill/scroll the screen (`V7`).
    if opts.kind == FormatKind::Vt && opts.extras.modes && term.modes.get(Mode::GraphemeCluster) {
        out.push_str("\x1b[?2027h");
    }

    let mut cur_style = Style::default();
    let mut cur_link: u32 = 0;
    let mut in_pending_wrap = false;

    screen.for_each_screen_row(start_y, end_y, |sy, row| {
        let is_last = sy == end_y;
        let soft_wrap = row.wrapped();

        match opts.kind {
            FormatKind::Plain => {
                format_row_plain(&row, opts.trim && !soft_wrap, &mut out);
                if !is_last && !(opts.unwrap && soft_wrap) {
                    out.push('\n');
                }
            }
            FormatKind::Vt => {
                // Soft-wrapped rows under `unwrap: true` rely on autowrap (enabled by caller's
                // preamble) to wrap cleanly at `cols` without emitting a hard CRLF. Only drop a
                // trailing `WideSpacerHead` when the next row actually starts with a wide head
                // so overwritten narrow continuations stay on the next row (`V7`).
                let trim_row = opts.trim && !soft_wrap;
                let will_soft_wrap = opts.unwrap && soft_wrap && !is_last;
                let drop_trailing_spacer = will_soft_wrap
                    && screen.screen_row(sy + 1).cells().first().is_some_and(|c| c.wide_tag() == WideTag::Wide);
                format_row_vt(
                    term,
                    &row,
                    RowVtOpts {
                        trim: trim_row,
                        entered_pending_wrap: in_pending_wrap,
                        will_soft_wrap,
                        drop_trailing_spacer,
                    },
                    &mut cur_style,
                    &mut cur_link,
                    &mut out,
                );
                if !is_last && !will_soft_wrap {
                    // Reset SGR/hyperlink before CRLF so BCE/links never bleed across newlines.
                    if cur_link != 0 {
                        out.push_str("\x1b]8;;\x1b\\");
                        cur_link = 0;
                    }
                    if !cur_style.is_default() {
                        out.push_str("\x1b[0m");
                        cur_style = Style::default();
                    }
                    out.push_str("\r\n");
                }
                in_pending_wrap = will_soft_wrap;
            }
        }
    });

    if opts.kind == FormatKind::Vt {
        if cur_link != 0 {
            out.push_str("\x1b]8;;\x1b\\");
        }
        if !cur_style.is_default() {
            out.push_str("\x1b[0m");
        }
        write_extras(term, opts.extras, &mut out);
    }

    out.into_bytes()
}

fn format_row_plain(row: &RowView<'_>, trim: bool, out: &mut String) {
    let cells = row.cells();
    let end = if trim {
        let mut e = cells.len();
        while e > 0 {
            let c = cells[e - 1];
            let blank = match c.wide_tag() {
                WideTag::WideTail => false,
                WideTag::WideSpacerHead => true,
                WideTag::Narrow | WideTag::Wide => c.content == 0 || c.content == u32::from(b' '),
            };
            if blank {
                e -= 1;
            } else {
                break;
            }
        }
        e
    } else {
        cells.len()
    };

    for &cell in &cells[..end] {
        match cell.wide_tag() {
            WideTag::WideTail => continue,
            WideTag::WideSpacerHead => {
                if !trim {
                    out.push(' ');
                }
            }
            WideTag::Narrow | WideTag::Wide => {
                if let Some(cluster) = row.cluster(cell.content) {
                    out.push_str(cluster);
                } else if cell.content == 0 {
                    out.push(' ');
                } else if let Some(ch) = char::from_u32(cell.content) {
                    out.push(if ch.is_control() { ' ' } else { ch });
                } else {
                    out.push(' ');
                }
            }
        }
    }
}

fn is_bg_only_style(st: Style) -> bool {
    st.fg_color == StyleColor::None
        && st.underline_color == StyleColor::None
        && st.flags == StyleFlags(0)
        && st.bg_color != StyleColor::None
}

fn push_cuf(n: usize, out: &mut String) {
    if n == 1 {
        out.push_str("\x1b[C");
    } else if n > 1 {
        let _ = write!(out, "\x1b[{n}C");
    }
}

#[derive(Clone, Copy)]
struct RowVtOpts {
    trim: bool,
    /// The previous row ended via soft autowrap (`will_soft_wrap`), leaving the viewer's cursor
    /// parked at `(cols - 1, prev_row)` with `pending_wrap = true`.
    entered_pending_wrap: bool,
    /// This row is soft-wrapped into the next emitted row (`opts.unwrap && soft_wrap && !is_last`),
    /// so the caller will not emit `\r\n` after it; this row must finish at `(cols - 1)` with
    /// `pending_wrap = true`.
    will_soft_wrap: bool,
    /// Drop a trailing default-styled `WideSpacerHead` because the next emitted row starts with
    /// a `WideTag::Wide` cell that will naturally trigger autowrap at the margin.
    drop_trailing_spacer: bool,
}

fn push_ech(n: usize, out: &mut String) {
    if n == 1 {
        out.push_str("\x1b[X");
    } else if n > 1 {
        let _ = write!(out, "\x1b[{n}X");
    }
}

/// When the viewer enters a row in `pending_wrap` from the previous soft-wrapped row, CUF/ECH/CRLF
/// would clear `pending_wrap` without advancing onto the continuation row (clobbering the previous
/// row's last cell or shifting all subsequent rows up by one). Printing one default-styled space
/// fires autowrap onto `(0, cur_row)` while preserving `prev_row.wrapped = true`, `\r` returns to
/// col 0, and `erase_col0` (`CSI X`) restores col 0 to unwritten `content == 0`.
fn materialize_pending_wrap(cur_style: &mut Style, cur_link: &mut u32, erase_col0: bool, out: &mut String) {
    if *cur_link != 0 {
        out.push_str("\x1b]8;;\x1b\\");
        *cur_link = 0;
    }
    if !cur_style.is_default() {
        out.push_str("\x1b[0m");
        *cur_style = Style::default();
    }
    out.push_str(" \r");
    if erase_col0 {
        out.push_str("\x1b[X");
    }
}

fn format_row_vt(
    term: &Terminal,
    row: &RowView<'_>,
    opts: RowVtOpts,
    cur_style: &mut Style,
    cur_link: &mut u32,
    out: &mut String,
) {
    let cells = row.cells();
    // Under `drop_trailing_spacer` (`unwrap: true` on a soft-wrapped row followed by a wide head):
    // if the final cell is a `WideSpacerHead` placed because a wide character wrapped onto the next
    // row, omit that trailing spacer so the next row's wide character naturally triggers autowrap
    // at the margin.
    let mut end = cells.len();
    let dropped_spacer = opts.drop_trailing_spacer
        && end > 0
        && cells[end - 1].wide_tag() == WideTag::WideSpacerHead
        && cells[end - 1].style_id == 0;
    if dropped_spacer {
        end -= 1;
    } else if opts.trim {
        while end > 0 {
            let x = end - 1;
            let c = cells[x];
            let blank = match c.wide_tag() {
                WideTag::WideTail => false,
                WideTag::WideSpacerHead => true,
                WideTag::Narrow | WideTag::Wide => c.content == 0 || c.content == u32::from(b' '),
            };
            if blank && c.style_id == 0 && !c.has_hyperlink() {
                end -= 1;
            } else {
                break;
            }
        }
    } else if !opts.will_soft_wrap {
        // Even when `trim == false` (live/view VT repaint), omit trailing unwritten empty cells
        // (`content == 0`, default style, no hyperlink) so a blank freshly-cleared screen stays
        // `content == 0` instead of filling every empty column with literal 0x20 spaces.
        while end > 0 {
            let c = cells[end - 1];
            if c.wide_tag() == WideTag::Narrow && c.content == 0 && c.style_id == 0 && !c.has_hyperlink() {
                end -= 1;
            } else {
                break;
            }
        }
    }

    if end == 0 {
        if opts.entered_pending_wrap {
            materialize_pending_wrap(cur_style, cur_link, true, out);
        }
        return;
    }

    // Track whether the viewer may have scroll-created this row under a non-default BCE background
    // (`D1`): hard CRLFs always reset SGR first, and `materialize_pending_wrap` resets SGR before
    // firing autowrap, so the only case where the viewer fills a newly scrolled row with a colored
    // BCE background is when `entered_pending_wrap` is active and the first emitted glyph at col 0
    // triggers autowrap with `st.bg_color != StyleColor::None`. On such rows, default-styled
    // unwritten runs must clear the scrolled-in fill with default `ECH` before `CUF`, and trailing
    // unwritten cells past `end` must clear with default `EL 0` (`CSI K`).
    let mut row_has_scrolled_bce_bg = false;

    let mut x = 0usize;
    while x < end {
        let cell = cells[x];
        if cell.wide_tag() == WideTag::WideTail {
            x += 1;
            continue;
        }

        // Preserve unwritten empty cells (`content == 0`) without turning them into literal `' '`:
        // - Default-styled, unlinked empty runs advance the cursor with `CSI n C` (CUF), preceded
        //   by default `CSI n X` (ECH) if this row may carry a scrolled-in BCE background (`D1`).
        // - BCE background-only empty runs erase with `CSI n X` (ECH) + `CSI n C` (CUF).
        // If this run starts at col 0 while the viewer is parked in `pending_wrap` from the
        // previous soft-wrapped row, materialize the wrap onto this row before emitting CUF/ECH.
        // If `will_soft_wrap` and the run reaches the right margin (`run_end == end`), leave the
        // preceding `run - 1` cells unwritten and print one space at the margin cell so it sets
        // `pending_wrap` for the next row.
        if cell.wide_tag() == WideTag::Narrow && cell.content == 0 && !cell.has_hyperlink() {
            if cell.style_id == 0 {
                let mut run_end = x;
                while run_end < end {
                    let c = cells[run_end];
                    if c.wide_tag() == WideTag::Narrow && c.content == 0 && c.style_id == 0 && !c.has_hyperlink() {
                        run_end += 1;
                    } else {
                        break;
                    }
                }
                let run = run_end - x;
                let need_margin_space = opts.will_soft_wrap && !dropped_spacer && run_end == end;
                let cuf_len = if need_margin_space { run - 1 } else { run };
                if x == 0 && opts.entered_pending_wrap && cuf_len > 0 {
                    materialize_pending_wrap(cur_style, cur_link, true, out);
                }
                if row_has_scrolled_bce_bg && cuf_len > 0 {
                    if *cur_link != 0 {
                        out.push_str("\x1b]8;;\x1b\\");
                        *cur_link = 0;
                    }
                    if !cur_style.is_default() {
                        out.push_str("\x1b[0m");
                        *cur_style = Style::default();
                    }
                    push_ech(cuf_len, out);
                }
                push_cuf(cuf_len, out);
                if need_margin_space {
                    if *cur_link != 0 {
                        out.push_str("\x1b]8;;\x1b\\");
                        *cur_link = 0;
                    }
                    if !cur_style.is_default() {
                        out.push_str("\x1b[0m");
                        *cur_style = Style::default();
                    }
                    out.push(' ');
                }
                x = run_end;
                continue;
            }
            let st = row.style(cell.style_id);
            if is_bg_only_style(st) {
                let sid = cell.style_id;
                let mut run_end = x;
                while run_end < end {
                    let c = cells[run_end];
                    if c.wide_tag() == WideTag::Narrow && c.content == 0 && c.style_id == sid && !c.has_hyperlink() {
                        run_end += 1;
                    } else {
                        break;
                    }
                }
                let run = run_end - x;
                let need_margin_space = opts.will_soft_wrap && !dropped_spacer && run_end == end;
                let ech_len = if need_margin_space { run - 1 } else { run };
                if x == 0 && opts.entered_pending_wrap && ech_len > 0 {
                    materialize_pending_wrap(cur_style, cur_link, false, out);
                }
                if *cur_link != 0 {
                    out.push_str("\x1b]8;;\x1b\\");
                    *cur_link = 0;
                }
                if st != *cur_style {
                    write_sgr(st, out);
                    *cur_style = st;
                }
                if ech_len > 0 {
                    push_ech(ech_len, out);
                    if run_end < end
                        || need_margin_space
                        || dropped_spacer
                        || (row_has_scrolled_bce_bg && !opts.will_soft_wrap && end < cells.len())
                    {
                        push_cuf(ech_len, out);
                    }
                }
                if need_margin_space {
                    out.push(' ');
                }
                x = run_end;
                continue;
            }
        }

        let st = row.style(cell.style_id);
        if x == 0 && opts.entered_pending_wrap && st.bg_color != StyleColor::None {
            row_has_scrolled_bce_bg = true;
        }
        if st != *cur_style {
            write_sgr(st, out);
            *cur_style = st;
        }
        let lid = if cell.has_hyperlink() { row.hyperlink_id(x) } else { 0 };
        if lid != *cur_link {
            if lid == 0 {
                out.push_str("\x1b]8;;\x1b\\");
            } else if let Some(uri) = term.hyperlink_uri(lid) {
                let _ = write!(out, "\x1b]8;;{uri}\x1b\\");
            }
            *cur_link = lid;
        }
        if cell.wide_tag() == WideTag::WideSpacerHead {
            out.push(' ');
        } else if let Some(cluster) = row.cluster(cell.content) {
            out.push_str(cluster);
        } else if cell.content == 0 {
            out.push(' ');
        } else if let Some(ch) = char::from_u32(cell.content) {
            out.push(if ch.is_control() { ' ' } else { ch });
        } else {
            out.push(' ');
        }
        x += 1;
    }

    if row_has_scrolled_bce_bg && !opts.will_soft_wrap && end < cells.len() {
        if *cur_link != 0 {
            out.push_str("\x1b]8;;\x1b\\");
            *cur_link = 0;
        }
        if !cur_style.is_default() {
            out.push_str("\x1b[0m");
            *cur_style = Style::default();
        }
        out.push_str("\x1b[K");
    }
}

/// Emit a complete SGR sequence setting `style` from a clean reset (`ESC [ 0 ... m`).
pub fn write_sgr(style: Style, out: &mut String) {
    if style.is_default() {
        out.push_str("\x1b[0m");
        return;
    }
    out.push_str("\x1b[0");
    let f = style.flags;
    if f.has(StyleFlags::BOLD) {
        out.push_str(";1");
    }
    if f.has(StyleFlags::FAINT) {
        out.push_str(";2");
    }
    if f.has(StyleFlags::ITALIC) {
        out.push_str(";3");
    }
    match f.underline() {
        Underline::None => {}
        Underline::Single => out.push_str(";4"),
        u => {
            let _ = write!(out, ";4:{}", u as u8);
        }
    }
    if f.has(StyleFlags::BLINK) {
        out.push_str(";5");
    }
    if f.has(StyleFlags::INVERSE) {
        out.push_str(";7");
    }
    if f.has(StyleFlags::INVISIBLE) {
        out.push_str(";8");
    }
    if f.has(StyleFlags::STRIKETHROUGH) {
        out.push_str(";9");
    }
    if f.has(StyleFlags::OVERLINE) {
        out.push_str(";53");
    }
    match style.fg_color {
        StyleColor::None => {}
        StyleColor::Palette(i) if i < 8 => {
            let _ = write!(out, ";{}", 30 + u16::from(i));
        }
        StyleColor::Palette(i) if i < 16 => {
            let _ = write!(out, ";{}", 90 + u16::from(i - 8));
        }
        StyleColor::Palette(i) => {
            let _ = write!(out, ";38;5;{i}");
        }
        StyleColor::Rgb(c) => {
            let _ = write!(out, ";38;2;{};{};{}", c.r, c.g, c.b);
        }
    }
    match style.bg_color {
        StyleColor::None => {}
        StyleColor::Palette(i) if i < 8 => {
            let _ = write!(out, ";{}", 40 + u16::from(i));
        }
        StyleColor::Palette(i) if i < 16 => {
            let _ = write!(out, ";{}", 100 + u16::from(i - 8));
        }
        StyleColor::Palette(i) => {
            let _ = write!(out, ";48;5;{i}");
        }
        StyleColor::Rgb(c) => {
            let _ = write!(out, ";48;2;{};{};{}", c.r, c.g, c.b);
        }
    }
    match style.underline_color {
        StyleColor::None => {}
        StyleColor::Palette(i) => {
            let _ = write!(out, ";58:5:{i}");
        }
        StyleColor::Rgb(c) => {
            let _ = write!(out, ";58:2::{}:{}:{}", c.r, c.g, c.b);
        }
    }
    out.push('m');
}

fn write_extras(term: &Terminal, extras: FormatExtras, out: &mut String) {
    let screen = term.screen();

    // 1. Tabstops (only when they differ from default 8-column interval).
    if extras.tabstops {
        let mut custom = false;
        for c in 0..screen.cols {
            if term.tabstops.get(c) != (c % TABSTOP_INTERVAL == 0) {
                custom = true;
                break;
            }
        }
        if custom {
            out.push_str("\x1b[3g");
            for c in 0..screen.cols {
                if term.tabstops.get(c) {
                    let _ = write!(out, "\x1b[{}G\x1bH", c + 1);
                }
            }
        }
    }

    // 2. Charsets (G0..G3 and active GL shift).
    if extras.charsets {
        let cs = &screen.charsets;
        let desig = ['(', ')', '*', '+'];
        for (i, &cset) in cs.charsets.iter().enumerate() {
            let code = match cset {
                Charset::Utf8 | Charset::Ascii => continue,
                Charset::British => 'A',
                Charset::DecSpecial => '0',
            };
            let _ = write!(out, "\x1b{}{code}", desig[i]);
        }
        match cs.gl {
            Slot::G0 => {}
            Slot::G1 => out.push('\x0e'),
            Slot::G2 => out.push_str("\x1bn"),
            Slot::G3 => out.push_str("\x1bo"),
        }
    }

    // 3. Margins (must precede cursor positioning since DECSTBM/DECLRMM home the cursor).
    if extras.margins {
        if screen.scroll_top != 0 || screen.scroll_bottom + 1 != screen.rows {
            let _ = write!(out, "\x1b[{};{}r", screen.scroll_top + 1, screen.scroll_bottom + 1);
        }
        if term.modes.get(Mode::EnableLeftAndRightMargin) {
            out.push_str("\x1b[?69h");
            if screen.left_margin != 0 || screen.right_margin + 1 != screen.cols {
                let _ = write!(out, "\x1b[{};{}s", screen.left_margin + 1, screen.right_margin + 1);
            }
        }
    }

    // 4. Modes differing from their defaults (Origin last among positioning modes, before CUP;
    //    active mouse tracking/format re-emitted last so last-DECSET-wins reproduces exact live
    //    mouse state even when multiple mode bits are set — `V7`).
    if extras.modes {
        for &mode in &ALL_MODES {
            if matches!(
                mode,
                Mode::AltScreenLegacy
                    | Mode::AltScreen
                    | Mode::SaveCursor
                    | Mode::AltScreenSaveCursorClearEnter
                    | Mode::Column132
                    | Mode::EnableLeftAndRightMargin
                    | Mode::Origin
                    | Mode::GraphemeCluster
            ) {
                continue;
            }
            let (num, is_ansi, default) = mode_entry(mode);
            let cur = term.modes.get(mode);
            if cur != default {
                let prefix = if is_ansi { "" } else { "?" };
                let suffix = if cur { 'h' } else { 'l' };
                let _ = write!(out, "\x1b[{prefix}{num}{suffix}");
            }
        }
        // Re-assert winning last-DECSET mouse tracking & format modes (or clear if an unset
        // sibling reset turned tracking/format off while leaving another mode bit set — `V7`).
        match term.mouse_tracking {
            crate::MouseTracking::Off => {
                if term.is_mouse_tracking() {
                    for (m, num) in [
                        (Mode::MouseEventX10, 9u16),
                        (Mode::MouseEventNormal, 1000),
                        (Mode::MouseEventButton, 1002),
                        (Mode::MouseEventAny, 1003),
                    ] {
                        if !term.modes.get(m) {
                            let _ = write!(out, "\x1b[?{num}l");
                            break;
                        }
                    }
                }
            }
            crate::MouseTracking::X10 => out.push_str("\x1b[?9h"),
            crate::MouseTracking::Normal => out.push_str("\x1b[?1000h"),
            crate::MouseTracking::Button => out.push_str("\x1b[?1002h"),
            crate::MouseTracking::Any => out.push_str("\x1b[?1003h"),
        }
        match term.mouse_format {
            crate::MouseFormat::X10 => {
                if term.modes.get(Mode::MouseFormatUtf8)
                    || term.modes.get(Mode::MouseFormatSgr)
                    || term.modes.get(Mode::MouseFormatUrxvt)
                    || term.modes.get(Mode::MouseFormatSgrPixels)
                {
                    for (m, num) in [
                        (Mode::MouseFormatUtf8, 1005u16),
                        (Mode::MouseFormatSgr, 1006),
                        (Mode::MouseFormatUrxvt, 1015),
                        (Mode::MouseFormatSgrPixels, 1016),
                    ] {
                        if !term.modes.get(m) {
                            let _ = write!(out, "\x1b[?{num}l");
                            break;
                        }
                    }
                }
            }
            crate::MouseFormat::Utf8 => out.push_str("\x1b[?1005h"),
            crate::MouseFormat::Sgr => out.push_str("\x1b[?1006h"),
            crate::MouseFormat::Urxvt => out.push_str("\x1b[?1015h"),
            crate::MouseFormat::SgrPixels => out.push_str("\x1b[?1016h"),
        }
        // Keypad application mode (`ESC =` / `ESC >`) is covered via `?66` above, and DECOM
        // (`?6`) is set right before CUP so CUP coordinates interpret origin consistently.
        if term.modes.get(Mode::Origin) {
            out.push_str("\x1b[?6h");
        }
    }

    // 5. Keyboard protocol state (Kitty stack + modifyOtherKeys).
    if extras.keyboard {
        let stack = match term.active {
            ActiveScreen::Primary => &term.kitty_flags_primary,
            ActiveScreen::Alternate => &term.kitty_flags_alternate,
        };
        for &flags in stack {
            let _ = write!(out, "\x1b[>{flags}u");
        }
        if term.modify_other_keys != 0 {
            let _ = write!(out, "\x1b[>4;{}m", term.modify_other_keys);
        }
    }

    // 6. Working directory (OSC 7).
    if extras.pwd && !term.pwd.is_empty() {
        let clean_pwd: String =
            term.pwd.chars().filter(|&c| !(c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c))).collect();
        let _ = write!(out, "\x1b]7;{clean_pwd}\x1b\\");
    }

    // 7. Cursor position and shape (after margins & DECOM!).
    if extras.cursor {
        let (row_1, col_1) = if term.modes.get(Mode::Origin) {
            (
                screen.cursor.y.saturating_sub(screen.scroll_top) + 1,
                screen.cursor.x.saturating_sub(screen.left_margin) + 1,
            )
        } else {
            (screen.cursor.y + 1, screen.cursor.x + 1)
        };
        let _ = write!(out, "\x1b[{row_1};{col_1}H");
        let decscusr = match term.cursor_style {
            CursorStyle::Default => None,
            CursorStyle::BlinkingBlock => Some(1),
            CursorStyle::SteadyBlock => Some(2),
            CursorStyle::BlinkingUnderline => Some(3),
            CursorStyle::SteadyUnderline => Some(4),
            CursorStyle::BlinkingBar => Some(5),
            CursorStyle::SteadyBar => Some(6),
        };
        if let Some(code) = decscusr {
            let _ = write!(out, "\x1b[{code} q");
        }
    }

    // 8. Active SGR pen and active OSC 8 hyperlink.
    if extras.pen && !screen.cursor.style.is_default() {
        write_sgr(screen.cursor.style, out);
    }
    if extras.hyperlink {
        let lid = term.current_hyperlink_id();
        if lid != 0
            && let Some(uri) = term.hyperlink_uri(lid)
        {
            let _ = write!(out, "\x1b]8;;{uri}\x1b\\");
        }
    }
}
