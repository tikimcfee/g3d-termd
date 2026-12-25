//! Building `REPAINT` bytes and `capture` text/grid from `g3d-vt` (PROTOCOL.md, "REPAINT").

use g3d_vt::{
    FormatExtras, FormatKind, FormatOptions, Mode, Rgb, Stream, Style, StyleColor, StyleFlags, Terminal, Underline,
    WideTag, format_rows,
};
use g3d_wire::frame;
use g3d_wire::msg::{GridAttr, GridColor, GridCursor, GridRow, GridRun};

/// Every repaint starts here: abort any unfinished escape sequence (CAN, ST), end any open
/// synchronized-update frame (DEC 2026), leave the alternate screen, soft-reset, put back the
/// modes a soft reset leaves alone (autowrap on; mouse reporting, focus events, bracketed paste
/// and Kitty keyboard flags off), then home and clear. The formatter then sets every mode that
/// differs from its default, so the viewer ends in termd's state whatever it held before.
const PREAMBLE: &[u8] = b"\x18\x1b\\\x1b[?2026l\x1b[?1049l\x1b[!p\x1b[?7h\
\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\
\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[H\x1b[2J";

fn osc_color(out: &mut Vec<u8>, prefix: &str, c: Rgb) {
    out.extend_from_slice(
        format!("\x1b]{prefix};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\", c.r, c.r, c.g, c.g, c.b, c.b)
            .as_bytes(),
    );
}

/// Drops C0/C1 controls from a title so it can't end its OSC early.
pub fn clean_title(t: &str) -> String {
    t.chars().filter(|&c| !(c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c))).collect()
}

/// The live screen as VT bytes: after writing them to a viewer of the terminal's size, the
/// viewer shows what `t` shows and parses the bytes that follow correctly.
pub fn live(t: &mut Terminal, stream: &Stream, history_rows: u32) -> Vec<u8> {
    let rows = t.rows() as u32;
    let mut out = PREAMBLE.to_vec();

    // History first, so it scrolls into the viewer's own scrollback.
    let sb = t.screen().scrollback_len() as u32;
    let n = history_rows.min(sb);
    if n > 0 {
        let hist =
            format_rows(t, (sb - n) as usize, (sb - 1) as usize, FormatOptions::vt(true, true, FormatExtras::NONE));
        out.extend_from_slice(&hist);
        out.extend_from_slice(b"\x1b[0m\r\n");
        // The last rows printed are still on screen: push exactly those off the top.
        let on_screen = n.min(rows.saturating_sub(1));
        out.extend_from_slice(format!("\x1b[{rows};1H").as_bytes());
        out.extend(std::iter::repeat_n(b'\n', on_screen as usize));
        out.extend_from_slice(b"\x1b[H\x1b[2J");
    }

    // The active area with its modes, margins, tab stops, charsets, keyboard modes and
    // cursor. Synchronized output stays out: a viewer would wait for an end that already
    // happened. The palette is restored below, only where it differs.
    let sync = t.modes.get(Mode::SynchronizedOutput);
    if sync {
        t.modes.set(Mode::SynchronizedOutput, false);
    }
    let total = t.screen().total_rows();
    let active_start = total.saturating_sub(t.rows());
    let screen =
        format_rows(t, active_start, total.saturating_sub(1), FormatOptions::vt(false, true, FormatExtras::ALL));
    if sync {
        t.modes.set(Mode::SynchronizedOutput, true);
    }
    out.extend_from_slice(&screen);

    // Colours the program changed.
    for i in 0..256usize {
        if t.palette[i] != t.base_palette[i] {
            osc_color(&mut out, &format!("4;{i}"), t.palette[i]);
        }
    }
    if t.default_fg != t.base_fg {
        osc_color(&mut out, "10", t.default_fg);
    }
    if t.default_bg != t.base_bg {
        osc_color(&mut out, "11", t.default_bg);
    }
    if let Some(c) = t.cursor_color
        && Some(c) != t.base_cursor
    {
        osc_color(&mut out, "12", c);
    }
    let title = clean_title(&t.title);
    out.extend_from_slice(format!("\x1b]2;{title}\x07").as_bytes());

    // The program's unfinished escape sequence, so the next OUTPUT byte continues it.
    out.extend_from_slice(stream.continuation_bytes());
    out
}

/// A scrollback view: the `rows` rows starting at screen row `top`, cursor hidden.
pub fn view(t: &Terminal, top: u32) -> Vec<u8> {
    let rows = t.rows() as u32;
    let mut out = PREAMBLE.to_vec();
    if rows > 0 {
        out.extend_from_slice(&format_rows(
            t,
            top as usize,
            top.saturating_add(rows - 1) as usize,
            FormatOptions::vt(false, false, FormatExtras::NONE),
        ));
    }
    out.extend_from_slice(b"\x1b[0m\x1b[?25l");
    out
}

/// The screen plus up to `history_rows` scrollback rows as text: `(text, rows)`.
pub fn capture(t: &Terminal, vt: bool, history_rows: u32, unwrap: bool) -> (String, u64) {
    let rows = t.rows() as u32;
    let total = t.screen().total_rows() as u32;
    let n = history_rows.min(total.saturating_sub(rows));
    let top = total.saturating_sub(rows).saturating_sub(n);
    let opts = FormatOptions {
        kind: if vt { FormatKind::Vt } else { FormatKind::Plain },
        trim: true,
        unwrap,
        extras: FormatExtras::NONE,
    };
    let bytes = format_rows(t, top as usize, total.saturating_sub(1) as usize, opts);
    (String::from_utf8_lossy(&bytes).into_owned(), u64::from(rows + n))
}

/// One cell of a line being read for a grid capture: where its text starts in the line's text,
/// its style, and whether it draws no character.
struct GridCell {
    at: usize,
    style: Style,
    blank: bool,
}

/// A wire colour from a style colour; `None` when unset.
fn grid_color(c: StyleColor) -> Option<GridColor> {
    match c {
        StyleColor::None => None,
        StyleColor::Palette(i) => Some(GridColor::Palette(i)),
        StyleColor::Rgb(c) => Some(GridColor::Rgb(c.r, c.g, c.b)),
    }
}

/// A run of `text` in style `s`.
fn grid_run(text: &str, s: Style) -> GridRun {
    let f = s.flags;
    let flags = [
        (f.has(StyleFlags::BOLD), GridAttr::Bold),
        (f.has(StyleFlags::FAINT), GridAttr::Faint),
        (f.has(StyleFlags::ITALIC), GridAttr::Italic),
        (f.has(StyleFlags::BLINK), GridAttr::Blink),
        (f.has(StyleFlags::INVERSE), GridAttr::Inverse),
        (f.has(StyleFlags::INVISIBLE), GridAttr::Invisible),
        (f.has(StyleFlags::STRIKETHROUGH), GridAttr::Strikethrough),
        (f.has(StyleFlags::OVERLINE), GridAttr::Overline),
    ];
    let mut attrs: Vec<GridAttr> = flags.iter().filter(|(on, _)| *on).map(|(_, a)| *a).collect();
    match f.underline() {
        Underline::None => {}
        Underline::Single => attrs.push(GridAttr::Underline),
        Underline::Double => attrs.push(GridAttr::UnderlineDouble),
        Underline::Curly => attrs.push(GridAttr::UnderlineCurly),
        Underline::Dotted => attrs.push(GridAttr::UnderlineDotted),
        Underline::Dashed => attrs.push(GridAttr::UnderlineDashed),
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
/// a `CaptureGridReply` (PROTOCOL.md, `capture`'s `"grid"`), read directly from `g3d-vt`'s
/// unified [`g3d_vt::RowView`] (`S6`).
pub fn capture_grid_reply_frame(
    t: &Terminal,
    req: u64,
    history_rows: u32,
    unwrap: bool,
    max: usize,
) -> Result<Vec<u8>, GridError> {
    use std::io::Write as _;

    let screen = t.screen();
    let cols = screen.cols as u16;
    let rows = screen.rows as u32;
    let total = screen.total_rows() as u32;
    let n = history_rows.min(total.saturating_sub(rows));
    let (active, top) = (total - rows, total - rows - n);
    let asked = u64::from(rows + n);
    let default = Style::default();
    let cur_x = screen.cursor.x.min(screen.cols.saturating_sub(1)) as u32;
    let cur_y = active + screen.cursor.y.min(screen.rows.saturating_sub(1)) as u32;
    let visible = t.modes.get(Mode::CursorVisible);

    let min_suffix_len = if cur_y >= top && cur_y < total {
        let min_cursor = GridCursor { row: 0, col: u64::from(cur_x), visible };
        br#"],"cursor":"#.len() + frame::json_len(&min_cursor) + 1
    } else {
        2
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

        let rv = screen.screen_row(y as usize);
        let wrapped = rv.wrapped();
        for &cell in rv.cells() {
            let wide = cell.wide_tag();
            if wide == WideTag::WideTail {
                continue;
            }
            let style = rv.style(cell.style_id);
            let at = text.len();
            let blank = if wide == WideTag::WideSpacerHead || cell.content == 0 {
                text.push(' ');
                true
            } else if let Some(cluster) = rv.cluster(cell.content) {
                text.push_str(cluster);
                false
            } else {
                let c = char::from_u32(cell.content).unwrap_or(char::REPLACEMENT_CHARACTER);
                let shown = if c.is_control() { char::REPLACEMENT_CHARACTER } else { c };
                text.push(shown);
                shown == ' '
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
        let mut t = Terminal::new(12, 15);
        let mut s = Stream::new();
        s.process(
            b"h0\r\nh1\r\nh2\r\n\
              plain \x1b[32mgreen\x1b[0m\r\n\
              \x1b[1;38;2;128;160;255;48;5;236mrgb\x1b[0m\x1b[4:3;58;5;9mu\x1b[0m\r\n\
              0123456789abcdef\r\n\
              \xe6\xbc\xa2\xe5\xad\x97e\xcc\x81\r\n\
              \x1b[15;11Htail",
            &mut t,
        );

        for (history_rows, unwrap, req) in [(0, false, 11u64), (2, false, 99), (2, true, 1234)] {
            let full = capture_grid_reply_frame(&t, req, history_rows, unwrap, frame::DEFAULT_MAX_FRAME).unwrap();
            let payload_len = full.len() - HEADER_LEN;
            let (head, body) = decode_reply_frame(&full, payload_len);
            assert_eq!(head.req, req);

            let reference = encode_json(ty::REPLY, 0, &ReplyOk { req, ok: true, body: &body });
            assert_eq!(full, reference, "history_rows={history_rows}, unwrap={unwrap}");

            let exact = capture_grid_reply_frame(&t, req, history_rows, unwrap, payload_len).unwrap();
            assert_eq!(exact, full);

            let err = capture_grid_reply_frame(&t, req, history_rows, unwrap, payload_len - 1).unwrap_err();
            match err {
                GridError::TooLarge { asked, read, bytes, max } => {
                    assert_eq!(asked, body.rows);
                    assert_eq!(max, payload_len - 1);
                    assert!(bytes > max, "bytes={bytes} must exceed max={max}");
                    assert!(read <= asked);
                }
            }
        }
    }

    #[test]
    fn capture_grid_reply_frame_stops_early_and_rejects_tiny_max() {
        let mut t = Terminal::new(20, 20);
        let mut s = Stream::new();
        for i in 0..20 {
            s.process(format!("row {i:02} styled \x1b[31mred\x1b[0m\r\n").as_bytes(), &mut t);
        }
        let err = capture_grid_reply_frame(&t, 7, 0, false, 300).unwrap_err();
        match err {
            GridError::TooLarge { asked, read, bytes, max } => {
                assert_eq!((asked, max), (20, 300));
                assert!(read > 0 && read < asked, "expected early stop: read={read}, asked={asked}");
                assert!(bytes > max, "bytes={bytes} must exceed max={max}");
            }
        }

        let err = capture_grid_reply_frame(&t, 7, 0, false, 16).unwrap_err();
        match err {
            GridError::TooLarge { asked, read, bytes, max } => {
                assert_eq!((asked, read, max), (20, 0, 16));
                assert!(bytes > max, "bytes={bytes} must exceed max={max}");
            }
        }
    }
}
