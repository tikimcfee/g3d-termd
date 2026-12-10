//! Building `REPAINT` bytes and `capture` text from a terminal (PROTOCOL.md, "REPAINT").

use g3d_wire::frame;
use g3d_wire::msg::{GridAttr, GridColor, GridCursor, GridRow, GridRun};
use libghostty_vt::Terminal;
use libghostty_vt::color::Rgb;
use libghostty_vt::fmt::{Extras, Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::point::{Coordinate, Point};
use libghostty_vt::screen::{CellContentTag, CellWide};
use libghostty_vt::selection::Selection;
use libghostty_vt::style::{Style, StyleColor, Underline};

/// Every repaint starts here: abort any unfinished escape sequence (CAN, ST), end any open
/// synchronized-update frame (DEC 2026), leave the alternate screen, soft-reset, put back the
/// modes a soft reset leaves alone (autowrap on; mouse reporting, focus events, bracketed paste
/// and Kitty keyboard flags off), then home and clear. The formatter then sets every mode that
/// differs from its default, so the viewer ends in termd's state whatever it held before.
const PREAMBLE: &[u8] = b"\x18\x1b\\\x1b[?2026l\x1b[?1049l\x1b[!p\x1b[?7h\
\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\
\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[H\x1b[2J";

type Term = Terminal<'static, 'static>;

/// Formats the rows between two points (inclusive) with the given format and extras.
fn format_range(
    t: &Term,
    start: Point,
    end: Point,
    format: Format,
    extras: Extras,
    trim: bool,
    unwrap: bool,
) -> Vec<u8> {
    let mut f = Formatter::new(t).expect("formatter");
    f.set_format(format).expect("format").set_extras(extras).expect("extras").set_trim(trim).expect("trim");
    f.set_unwrap(unwrap).expect("unwrap");
    let a = t.grid_ref(start).expect("start point in range");
    let b = t.grid_ref(end).expect("end point in range");
    let sel = Selection::new(a, b, false);
    // SAFETY: the selection's grid refs point into `t`, which is not modified while `f`
    // formats (both borrow it immutably for this scope).
    unsafe { f.set_selection(Some(&sel)).expect("selection") };
    f.format_alloc(None).expect("format_alloc").to_vec()
}

fn osc_color(out: &mut Vec<u8>, prefix: &str, c: Rgb) {
    out.extend_from_slice(
        format!("\x1b]{prefix};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\", c.r, c.r, c.g, c.g, c.b, c.b)
            .as_bytes(),
    );
}

/// Drops C0/C1 controls from a title so it can't end its OSC early.
pub fn clean_title(t: &[u8]) -> String {
    String::from_utf8_lossy(t).chars().filter(|&c| !(c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c))).collect()
}

/// The live screen as VT bytes: after writing them to a viewer of the terminal's size, the
/// viewer shows what `t` shows and parses the bytes that follow correctly.
pub fn live(t: &mut Term, history_rows: u32) -> Vec<u8> {
    let cols = t.cols().expect("cols");
    let rows = t.rows().expect("rows");
    let mut out = PREAMBLE.to_vec();

    // History first, so it scrolls into the viewer's own scrollback.
    let sb = t.scrollback_rows().unwrap_or(0) as u32;
    let n = history_rows.min(sb);
    if n > 0 {
        let hist = format_range(
            t,
            Point::History(Coordinate { x: 0, y: sb - n }),
            Point::History(Coordinate { x: cols - 1, y: sb - 1 }),
            Format::Vt,
            Extras::NONE,
            true,
            true,
        );
        out.extend_from_slice(&hist);
        out.extend_from_slice(b"\x1b[0m\r\n");
        // The last rows printed are still on screen: push exactly those off the top.
        let on_screen = n.min(u32::from(rows) - 1);
        out.extend_from_slice(format!("\x1b[{rows};1H").as_bytes());
        out.extend(std::iter::repeat_n(b'\n', on_screen as usize));
        out.extend_from_slice(b"\x1b[H\x1b[2J");
    }

    // The active area with its modes, margins, tab stops, charsets, keyboard modes and
    // cursor. Synchronized output stays out: a viewer would wait for an end that already
    // happened. The palette is restored below, only where it differs.
    let sync = t.mode(Mode::SYNC_OUTPUT).unwrap_or(false);
    if sync {
        let _ = t.set_mode(Mode::SYNC_OUTPUT, false);
    }
    // `unwrap: true` omits hard `\r\n` after soft-wrapped rows so a viewer's autowrap (set on by
    // PREAMBLE, or restored by `Extras::ALL`) reconstructs `row.wrap` rather than turning every
    // wrapped line into hard line breaks.
    let screen = format_range(
        t,
        Point::Active(Coordinate { x: 0, y: 0 }),
        Point::Active(Coordinate { x: cols - 1, y: u32::from(rows) - 1 }),
        Format::Vt,
        Extras::ALL & !Extras::PALETTE,
        false,
        true,
    );
    if sync {
        let _ = t.set_mode(Mode::SYNC_OUTPUT, true);
    }
    out.extend_from_slice(&screen);

    // Colours the program changed.
    if let (Ok(cur), Ok(def)) = (t.color_palette(), t.default_color_palette()) {
        for i in 0..256 {
            if cur.0[i] != def.0[i] {
                osc_color(&mut out, &format!("4;{i}"), cur.0[i]);
            }
        }
    }
    for (code, cur, def) in [
        ("10", t.fg_color(), t.default_fg_color()),
        ("11", t.bg_color(), t.default_bg_color()),
        ("12", t.cursor_color(), t.default_cursor_color()),
    ] {
        if let (Ok(Some(c)), Ok(d)) = (cur, def)
            && Some(c) != d
        {
            osc_color(&mut out, code, c);
        }
    }
    let title = clean_title(t.title().unwrap_or(b""));
    out.extend_from_slice(format!("\x1b]2;{title}\x07").as_bytes());

    // The program's unfinished escape sequence, so the next OUTPUT byte continues it.
    let _ = t.continuation_write(&mut out);
    out
}

/// A scrollback view: the `rows` rows starting at screen row `top`, cursor hidden.
pub fn view(t: &Term, top: u32) -> Vec<u8> {
    let cols = t.cols().expect("cols");
    let rows = u32::from(t.rows().expect("rows"));
    let mut out = PREAMBLE.to_vec();
    out.extend_from_slice(&format_range(
        t,
        Point::Screen(Coordinate { x: 0, y: top }),
        Point::Screen(Coordinate { x: cols - 1, y: top + rows - 1 }),
        Format::Vt,
        Extras::NONE,
        false,
        false,
    ));
    out.extend_from_slice(b"\x1b[0m\x1b[?25l");
    out
}

/// The screen plus up to `history_rows` scrollback rows as text: `(text, rows)`.
pub fn capture(t: &Term, vt: bool, history_rows: u32, unwrap: bool) -> (String, u64) {
    let cols = t.cols().expect("cols");
    let rows = u32::from(t.rows().expect("rows"));
    let total = t.total_rows().expect("total_rows") as u32;
    let n = history_rows.min(total - rows);
    let top = total - rows - n;
    let bytes = format_range(
        t,
        Point::Screen(Coordinate { x: 0, y: top }),
        Point::Screen(Coordinate { x: cols - 1, y: total - 1 }),
        if vt { Format::Vt } else { Format::Plain },
        Extras::NONE,
        true,
        unwrap,
    );
    (String::from_utf8_lossy(&bytes).into_owned(), u64::from(rows + n))
}

/// One cell of a line being read for a grid capture: where its text starts in the line's text,
/// its style (with a bg-only cell's colour as its `bg`), and whether it draws no character.
struct GridCell {
    at: usize,
    style: Style,
    blank: bool,
}

/// A wire colour from a style colour; `None` when unset.
fn grid_color(c: StyleColor) -> Option<GridColor> {
    match c {
        StyleColor::None => None,
        StyleColor::Palette(i) => Some(GridColor::Palette(i.0)),
        StyleColor::Rgb(c) => Some(GridColor::Rgb(c.r, c.g, c.b)),
    }
}

/// A run of `text` in style `s`.
fn grid_run(text: &str, s: Style) -> GridRun {
    let flags = [
        (s.bold, GridAttr::Bold),
        (s.faint, GridAttr::Faint),
        (s.italic, GridAttr::Italic),
        (s.blink, GridAttr::Blink),
        (s.inverse, GridAttr::Inverse),
        (s.invisible, GridAttr::Invisible),
        (s.strikethrough, GridAttr::Strikethrough),
        (s.overline, GridAttr::Overline),
    ];
    let mut attrs: Vec<GridAttr> = flags.iter().filter(|(on, _)| *on).map(|(_, a)| *a).collect();
    match s.underline {
        Underline::None => {}
        Underline::Single => attrs.push(GridAttr::Underline),
        Underline::Double => attrs.push(GridAttr::UnderlineDouble),
        Underline::Curly => attrs.push(GridAttr::UnderlineCurly),
        Underline::Dotted => attrs.push(GridAttr::UnderlineDotted),
        Underline::Dashed => attrs.push(GridAttr::UnderlineDashed),
        // A kind added after this was written: still an underline.
        _ => attrs.push(GridAttr::Underline),
    }
    GridRun {
        text: text.to_owned(),
        fg: grid_color(s.fg_color),
        bg: grid_color(s.bg_color),
        underline_color: grid_color(s.underline_color),
        attrs,
    }
}

/// A line's cells as runs: trailing cells that are blank and default-styled dropped unless the
/// row is `wrapped` (it goes on in the next: its blanks are inside the line), then each maximal
/// span of one style as a run.
fn grid_row(text: &str, cells: &[GridCell], default: Style, wrapped: bool) -> GridRow {
    let end = if wrapped {
        cells.len()
    } else {
        cells.iter().rposition(|c| !(c.blank && c.style == default)).map_or(0, |i| i + 1)
    };
    let text_end = cells.get(end).map_or(text.len(), |c| c.at);
    let mut runs = Vec::new();
    let mut i = 0;
    while i < end {
        let s = cells[i].style;
        let j = (i..end).find(|&j| cells[j].style != s).unwrap_or(end);
        let to = if j < end { cells[j].at } else { text_end };
        runs.push(grid_run(&text[cells[i].at..to], s));
        i = j;
    }
    GridRow { wrapped, runs }
}

/// Why a grid capture has no reply.
#[derive(Debug)]
pub enum GridError {
    /// The reply would be over `max` bytes as JSON: found once the first `read` of the `asked`
    /// rows came to `bytes`, before reading the rest.
    TooLarge { asked: u64, read: u64, bytes: usize, max: usize },
    /// libghostty refused a read: what was read, where, and its error.
    Engine(String),
}

/// A character as a grid's `text` carries it: a control character (C0, DEL, C1), which the
/// engine may have stored in a cell, is U+FFFD, so `text` never holds one.
fn shown(c: char) -> char {
    if c.is_control() { char::REPLACEMENT_CHARACTER } else { c }
}

/// Bounded writer into a frame buffer that reserves `frame::HEADER_LEN` bytes at the start and
/// `reserved_suffix` bytes at the end, failing as soon as the projected payload would exceed `max`.
struct BoundedFrameWriter<'a> {
    buf: &'a mut Vec<u8>,
    max: usize,
    reserved_suffix: usize,
    over: Option<usize>,
}

impl std::io::Write for BoundedFrameWriter<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let payload_len = self.buf.len() - frame::HEADER_LEN;
        let projected = payload_len.saturating_add(b.len()).saturating_add(self.reserved_suffix);
        if projected > self.max {
            self.over = Some(projected);
            return Err(std::io::Error::other("grid reply payload limit exceeded"));
        }
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The screen plus up to `history_rows` scrollback rows as a complete `ty::REPLY` frame carrying
/// a `CaptureGridReply` (PROTOCOL.md, `capture`'s `"grid"`). Reads every cell through a grid ref
/// and encodes each row to JSON once directly into the frame buffer: a ref is valid only until the
/// terminal changes, and the caller holds the terminal throughout. Stops with `TooLarge` as soon
/// as the reply so far (including the closing suffix) would exceed `max` bytes of JSON payload, so
/// an oversized capture is never built whole.
pub fn capture_grid_reply_frame(
    t: &Term,
    req: u64,
    history_rows: u32,
    unwrap: bool,
    max: usize,
) -> Result<Vec<u8>, GridError> {
    use libghostty_vt::screen::cell::{Codepoint, ContentTag, HasStyling, HasText, Wide};
    use std::io::Write as _;

    let fail = |what: String| move |e: libghostty_vt::Error| GridError::Engine(format!("{what}: {e}"));
    let cols = t.cols().map_err(fail("cols".into()))?;
    let rows = u32::from(t.rows().map_err(fail("rows".into()))?);
    let total = t.total_rows().map_err(fail("total rows".into()))? as u32;
    let n = history_rows.min(total.saturating_sub(rows));
    let (active, top) = (total - rows, total - rows - n);
    let asked = u64::from(rows + n);
    let default = Style::default();
    // The cursor in screen coordinates (its own are the active area's, the screen's last rows).
    let cur_x = u32::from(t.cursor_x().map_err(fail("cursor x".into()))?);
    let cur_y = active + u32::from(t.cursor_y().map_err(fail("cursor y".into()))?);
    let visible = t.is_cursor_visible().map_err(fail("cursor visibility".into()))?;

    // Sound lower bound on the closing suffix before `y == cur_y` is reached; exact once
    // `cursor_suffix` is serialized (or immediately when the cursor lies outside `top..total`).
    let min_suffix_len = if cur_y >= top && cur_y < total {
        let min_cursor = GridCursor { row: 0, col: u64::from(cur_x), visible };
        br#"],"cursor":"#.len() + frame::json_len(&min_cursor) + 1
    } else {
        2 // "]}"
    };

    let mut out = Vec::with_capacity(frame::HEADER_LEN + 256);
    out.resize(frame::HEADER_LEN, 0);
    write!(out, r#"{{"req":{req},"ok":true,"rows":{asked},"cols":{cols},"grid":["#)
        .expect("writing to Vec cannot fail");
    let prefix_payload_len = out.len() - frame::HEADER_LEN;
    if prefix_payload_len.saturating_add(min_suffix_len) > max {
        return Err(GridError::TooLarge {
            asked,
            read: 0,
            bytes: prefix_payload_len.saturating_add(min_suffix_len),
            max,
        });
    }

    let mut grid_len: u64 = 0;
    let mut cursor_suffix: Option<Vec<u8>> = None;
    let mut text = String::new();
    let mut cells: Vec<GridCell> = Vec::with_capacity(usize::from(cols));
    let mut chars = vec!['\0'; 16];
    let mut line_top = top;
    for y in top..total {
        if y == cur_y {
            let c = GridCursor {
                row: grid_len,
                col: u64::from(y - line_top) * u64::from(cols) + u64::from(cur_x),
                visible,
            };
            let mut s = Vec::with_capacity(64);
            s.extend_from_slice(br#"],"cursor":"#);
            serde_json::to_writer(&mut s, &c).expect("GridCursor serializes");
            s.push(b'}');
            cursor_suffix = Some(s);
        }
        let mut wrapped = false;
        for x in 0..cols {
            // Screen rows by the active area, history rows by the history: libghostty resolves
            // a point by walking its pages from that area's top.
            let p = if y >= active {
                Point::Active(Coordinate { x, y: y - active })
            } else {
                Point::History(Coordinate { x, y })
            };
            let at_cell = || format!("the cell at column {x} of row {y}");
            let g = t.grid_ref(p).map_err(fail(at_cell()))?;
            if x == 0 {
                wrapped = g.row().and_then(|r| r.is_wrapped()).map_err(fail(format!("row {y}")))?;
            }
            let cell = g.cell().map_err(fail(at_cell()))?;
            let (wide, styled, tag, has_text, cp) =
                cell.get_multi((Wide, HasStyling, ContentTag, HasText, Codepoint)).map_err(fail(at_cell()))?;
            // A wide character's second cell: the character is in its first. (A spacer head, the
            // cell a wide character that didn't fit left at a row's end, is a blank like any.)
            if wide == CellWide::SpacerTail {
                continue;
            }
            let mut style = if styled { g.style().map_err(fail(at_cell()))? } else { default };
            match tag {
                CellContentTag::BgColorPalette => {
                    style.bg_color = StyleColor::Palette(cell.bg_color_palette().map_err(fail(at_cell()))?)
                }
                CellContentTag::BgColorRgb => {
                    style.bg_color = StyleColor::Rgb(cell.bg_color_rgb().map_err(fail(at_cell()))?)
                }
                _ => {}
            }
            let at = text.len();
            let blank = if !has_text {
                text.push(' ');
                true
            } else if tag == CellContentTag::CodepointGrapheme {
                let len = match g.graphemes(&mut chars) {
                    Err(libghostty_vt::Error::OutOfSpace { required }) => {
                        chars.resize(required, '\0');
                        g.graphemes(&mut chars)
                    }
                    r => r,
                }
                .map_err(fail(at_cell()))?;
                text.extend(chars[..len].iter().map(|&c| shown(c)));
                false
            } else {
                let c = shown(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
                text.push(c);
                c == ' '
            };
            cells.push(GridCell { at, style, blank });
        }
        if unwrap && wrapped && y + 1 < total {
            continue;
        }
        let row = grid_row(&text, &cells, default, wrapped && !unwrap);
        let reserved_suffix = cursor_suffix.as_ref().map_or(min_suffix_len, Vec::len);
        let mut w = BoundedFrameWriter { buf: &mut out, max, reserved_suffix, over: None };
        if grid_len > 0
            && let Err(e) = w.write_all(b",")
        {
            if let Some(bytes) = w.over {
                return Err(GridError::TooLarge { asked, read: u64::from(y + 1 - top), bytes, max });
            }
            panic!("grid separator write: {e}");
        }
        if let Err(e) = serde_json::to_writer(&mut w, &row) {
            if let Some(bytes) = w.over {
                return Err(GridError::TooLarge { asked, read: u64::from(y + 1 - top), bytes, max });
            }
            panic!("GridRow serializes: {e}");
        }
        grid_len += 1;
        text.clear();
        cells.clear();
        line_top = y + 1;
    }

    let suffix: &[u8] = cursor_suffix.as_deref().unwrap_or(b"]}");
    let final_payload_len = (out.len() - frame::HEADER_LEN).saturating_add(suffix.len());
    if final_payload_len > max {
        return Err(GridError::TooLarge { asked, read: asked, bytes: final_payload_len, max });
    }
    out.extend_from_slice(suffix);
    frame::write_header(&mut out[..frame::HEADER_LEN], frame::ty::REPLY, 0, final_payload_len);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use g3d_wire::frame::{FrameDecoder, HEADER_LEN, encode_json, ty};
    use g3d_wire::msg::{CaptureGridReply, ReplyHead, ReplyOk};

    fn decode_reply_frame(bytes: &[u8], max: usize) -> (ReplyHead, CaptureGridReply) {
        let mut dec = FrameDecoder::new(max);
        dec.feed(bytes);
        let f = dec.next_frame().unwrap().expect("whole frame");
        assert_eq!((f.ty, f.stream), (ty::REPLY, 0));
        assert_eq!(dec.pending(), 0);
        let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
        assert!(head.ok && head.error.is_none());
        let body: CaptureGridReply = serde_json::from_slice(&f.payload).unwrap();
        (head, body)
    }

    #[test]
    fn capture_grid_reply_frame_matches_encode_json_byte_for_byte_and_bounds_tightly() {
        // 15 rows so cursor lands on a 2-digit row (14) and exercises suffix growth over min_suffix_len.
        let mut t = Terminal::new(12, 15).unwrap();
        t.vt_write(
            b"h0\r\nh1\r\nh2\r\n\
              plain \x1b[32mgreen\x1b[0m\r\n\
              \x1b[1;38;2;128;160;255;48;5;236mrgb\x1b[0m\x1b[4:3;58;5;9mu\x1b[0m\r\n\
              0123456789abcdef\r\n\
              \xe6\xbc\xa2\xe5\xad\x97e\xcc\x81\r\n\
              \x1b[15;11Htail",
        );

        for (history_rows, unwrap, req) in [(0, false, 11u64), (2, false, 99), (2, true, 1234)] {
            let full = capture_grid_reply_frame(&t, req, history_rows, unwrap, frame::DEFAULT_MAX_FRAME).unwrap();
            let payload_len = full.len() - HEADER_LEN;
            let (head, body) = decode_reply_frame(&full, payload_len);
            assert_eq!(head.req, req);

            // Single-pass output must be byte-for-byte identical to `encode_json(ReplyOk<CaptureGridReply>)`.
            let reference = encode_json(ty::REPLY, 0, &ReplyOk { req, ok: true, body: &body });
            assert_eq!(full, reference, "history_rows={history_rows}, unwrap={unwrap}");

            // Exact fit at `max == payload_len` succeeds with identical bytes.
            let exact = capture_grid_reply_frame(&t, req, history_rows, unwrap, payload_len).unwrap();
            assert_eq!(exact, full);

            // One byte short (`max == payload_len - 1`) returns `TooLarge` with `bytes > max`.
            let err = capture_grid_reply_frame(&t, req, history_rows, unwrap, payload_len - 1).unwrap_err();
            match err {
                GridError::TooLarge { asked, read, bytes, max } => {
                    assert_eq!(asked, body.rows);
                    assert_eq!(max, payload_len - 1);
                    assert!(bytes > max, "bytes={bytes} must exceed max={max}");
                    assert!(read <= asked);
                }
                GridError::Engine(e) => panic!("unexpected engine error: {e}"),
            }
        }
    }

    #[test]
    fn capture_grid_reply_frame_stops_early_and_rejects_tiny_max() {
        let mut t = Terminal::new(20, 20).unwrap();
        for i in 0..20 {
            t.vt_write(format!("row {i:02} styled \x1b[31mred\x1b[0m\r\n").as_bytes());
        }
        // Small limit that fits only a few rows must stop well before all 20 rows.
        let err = capture_grid_reply_frame(&t, 7, 0, false, 300).unwrap_err();
        match err {
            GridError::TooLarge { asked, read, bytes, max } => {
                assert_eq!((asked, max), (20, 300));
                assert!(read > 0 && read < asked, "expected early stop: read={read}, asked={asked}");
                assert!(bytes > max, "bytes={bytes} must exceed max={max}");
            }
            GridError::Engine(e) => panic!("unexpected engine error: {e}"),
        }

        // Tiny limit smaller than prefix + cursor suffix fails before reading any rows.
        let err = capture_grid_reply_frame(&t, 7, 0, false, 16).unwrap_err();
        match err {
            GridError::TooLarge { asked, read, bytes, max } => {
                assert_eq!((asked, read, max), (20, 0, 16));
                assert!(bytes > max, "bytes={bytes} must exceed max={max}");
            }
            GridError::Engine(e) => panic!("unexpected engine error: {e}"),
        }
    }
}
