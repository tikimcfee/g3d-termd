//! Compact, bounds-checked pure-Rust binary snapshot codec for [`Terminal`] + [`Stream`].
//!
//! Preserves complete terminal state across daemon crash restores and same-engine upgrades:
//! both screens (scrollback + viewport cells, styles, UTF-8 grapheme clusters, hyperlinks,
//! row metadata, cursor, saved cursor, margins, charsets), modes (current + saved), tabstops,
//! palette + dynamic color overrides, cursor style, title, pwd, Kitty keyboard stacks,
//! `modifyOtherKeys`, mouse tracking/format, and in-flight stream continuation bytes.

use std::fmt;

use crate::term::charsets::{Charset, CharsetState, Slot};
use crate::term::color::Rgb;
use crate::term::modes::ModeState;
use crate::term::page::{Cell, RowFlags, SemanticPrompt, WideTag};
use crate::term::screen::{Cursor, CursorStyle, SavedCursor, Screen};
use crate::term::stream::Stream;
use crate::term::style::{Style, StyleColor, StyleFlags};
use crate::term::terminal::{ActiveScreen, MouseFormat, MouseTracking, Terminal};

const MAGIC: &[u8; 8] = b"G3DSNAP1";
const VERSION: u16 = 1;
const MAX_DIM: usize = 16_384;
const MAX_ROWS_PER_SCREEN: usize = 2_000_000;
/// Cap total grid cells per screen (`cols * total <= 32M` -> ~256 MiB max slab), preventing
/// crafted tiny snapshots from triggering multi-GiB allocation amplification (`V3`).
const MAX_TOTAL_CELLS: usize = 32_000_000;
const MAX_STRING_BYTES: usize = 1 << 20;
const MAX_LINKS: usize = 65_536;
const MAX_KITTY_STACK: usize = 64;

/// Error returned by [`decode_snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotError(pub String);

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SnapshotError {}

fn err(msg: impl Into<String>) -> SnapshotError {
    SnapshotError(msg.into())
}

// ---------------------------------------------------------------------------
// Writer helpers
// ---------------------------------------------------------------------------

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { buf: Vec::with_capacity(8192) }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn rgb(&mut self, c: Rgb) {
        self.buf.extend_from_slice(&[c.r, c.g, c.b]);
    }
    fn opt_rgb(&mut self, c: Option<Rgb>) {
        match c {
            Some(rgb) => {
                self.u8(1);
                self.rgb(rgb);
            }
            None => self.u8(0),
        }
    }
    fn style_color(&mut self, c: StyleColor) {
        match c {
            StyleColor::None => self.u8(0),
            StyleColor::Palette(i) => {
                self.u8(1);
                self.u8(i);
            }
            StyleColor::Rgb(rgb) => {
                self.u8(2);
                self.rgb(rgb);
            }
        }
    }
    fn style(&mut self, s: Style) {
        self.style_color(s.fg_color);
        self.style_color(s.bg_color);
        self.style_color(s.underline_color);
        self.u16(s.flags.0);
    }
    fn charsets(&mut self, cs: &CharsetState) {
        for c in cs.charsets {
            self.u8(match c {
                Charset::Utf8 => 0,
                Charset::Ascii => 1,
                Charset::British => 2,
                Charset::DecSpecial => 3,
            });
        }
        self.u8(cs.gl as u8);
        self.u8(match cs.single_shift {
            None => 0xff,
            Some(s) => s as u8,
        });
    }
}

// ---------------------------------------------------------------------------
// Reader helpers
// ---------------------------------------------------------------------------

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self.pos.checked_add(n).ok_or_else(|| err("snapshot offset overflow"))?;
        if end > self.data.len() {
            return Err(err("unexpected EOF in snapshot"));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> Result<bool, SnapshotError> {
        Ok(self.u8()? != 0)
    }
    fn u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8], SnapshotError> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(err("snapshot byte slice exceeds limit"));
        }
        self.take(len)
    }
    fn string(&mut self, max: usize) -> Result<String, SnapshotError> {
        let b = self.bytes(max)?;
        std::str::from_utf8(b).map(str::to_owned).map_err(|_| err("invalid UTF-8 in snapshot"))
    }
    fn rgb(&mut self) -> Result<Rgb, SnapshotError> {
        let b = self.take(3)?;
        Ok(Rgb::new(b[0], b[1], b[2]))
    }
    fn opt_rgb(&mut self) -> Result<Option<Rgb>, SnapshotError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.rgb()?)),
            _ => Err(err("invalid Option<Rgb> tag")),
        }
    }
    fn style_color(&mut self) -> Result<StyleColor, SnapshotError> {
        match self.u8()? {
            0 => Ok(StyleColor::None),
            1 => Ok(StyleColor::Palette(self.u8()?)),
            2 => Ok(StyleColor::Rgb(self.rgb()?)),
            _ => Err(err("invalid StyleColor tag")),
        }
    }
    fn style(&mut self) -> Result<Style, SnapshotError> {
        let fg_color = self.style_color()?;
        let bg_color = self.style_color()?;
        let underline_color = self.style_color()?;
        let flags = StyleFlags(self.u16()?);
        Ok(Style { fg_color, bg_color, underline_color, flags })
    }
    fn charsets(&mut self) -> Result<CharsetState, SnapshotError> {
        let mut charsets = [Charset::Utf8; 4];
        for slot in &mut charsets {
            *slot = match self.u8()? {
                0 => Charset::Utf8,
                1 => Charset::Ascii,
                2 => Charset::British,
                3 => Charset::DecSpecial,
                _ => return Err(err("invalid charset tag")),
            };
        }
        let decode_slot = |v: u8| match v {
            0 => Ok(Slot::G0),
            1 => Ok(Slot::G1),
            2 => Ok(Slot::G2),
            3 => Ok(Slot::G3),
            _ => Err(err("invalid charset slot")),
        };
        let gl = decode_slot(self.u8()?)?;
        let ss = self.u8()?;
        let single_shift = if ss == 0xff { None } else { Some(decode_slot(ss)?) };
        Ok(CharsetState { charsets, gl, single_shift })
    }
}

fn write_screen(w: &mut Writer, s: &Screen) {
    w.u32(s.cols as u32);
    w.u32(s.rows as u32);
    w.u32(s.max_scrollback as u32);
    w.u32(s.cursor.x as u32);
    w.u32(s.cursor.y as u32);
    w.style(s.cursor.style);
    w.bool(s.cursor.pending_wrap);
    match &s.saved_cursor {
        None => w.u8(0),
        Some(sc) => {
            w.u8(1);
            w.u32(sc.x as u32);
            w.u32(sc.y as u32);
            w.style(sc.style);
            w.bool(sc.pending_wrap);
            w.bool(sc.origin);
            w.charsets(&sc.charsets);
        }
    }
    w.charsets(&s.charsets);
    w.u32(s.scroll_top as u32);
    w.u32(s.scroll_bottom as u32);
    w.u32(s.left_margin as u32);
    w.u32(s.right_margin as u32);

    // Deduplicate non-default styles across the screen to keep snapshots compact.
    let mut style_vec: Vec<Style> = Vec::new();
    let mut style_map: std::collections::HashMap<Style, u32> = std::collections::HashMap::new();
    let total = s.total_rows();

    // Pre-pass: gather distinct styles across all rows in O(total_rows).
    if total > 0 {
        s.for_each_screen_row(0, total - 1, |_, rv| {
            if !rv.has_styles() {
                return;
            }
            for &cell in rv.cells() {
                if cell.style_id != 0 {
                    let st = rv.style(cell.style_id);
                    if !st.is_default() && !style_map.contains_key(&st) {
                        let idx = (style_vec.len() + 1) as u32;
                        style_vec.push(st);
                        style_map.insert(st, idx);
                    }
                }
            }
        });
    }
    w.u32(style_vec.len() as u32);
    for st in &style_vec {
        w.style(*st);
    }

    w.u32(total as u32);
    if total > 0 {
        s.for_each_screen_row(0, total - 1, |_, rv| {
            w.u64(rv.row_id());
            let mut rflags = 0u8;
            if rv.wrapped() {
                rflags |= RowFlags::WRAPPED;
            }
            if rv.wrap_continuation() {
                rflags |= RowFlags::WRAP_CONTINUATION;
            }
            if rv.is_blank() {
                rflags |= RowFlags::BLANK;
            }
            w.u8(rflags);
            w.u8(rv.semantic() as u8);
            let cells = rv.cells();
            // Trim trailing default-empty narrow cells for compact snapshots.
            let mut live = cells.len();
            while live > 0 {
                let c = cells[live - 1];
                if c.content == 0 && c.style_id == 0 && c.meta == 0 {
                    live -= 1;
                } else {
                    break;
                }
            }
            w.u16(live as u16);
            for (x, &cell) in cells[..live].iter().enumerate() {
                let mut flags = cell.wide_tag() as u8;
                if cell.is_protected() {
                    flags |= 1 << 2;
                }
                let st_idx = if cell.style_id == 0 {
                    0
                } else {
                    let st = rv.style(cell.style_id);
                    style_map.get(&st).copied().unwrap_or(0)
                };
                if st_idx != 0 {
                    flags |= 1 << 3;
                }
                let lid = if cell.has_hyperlink() { rv.hyperlink_id(x) } else { 0 };
                if lid != 0 {
                    flags |= 1 << 4;
                }
                let cluster = rv.cluster(cell.content);
                if cluster.is_some() {
                    flags |= 1 << 5;
                } else if cell.content != 0 {
                    flags |= 1 << 6;
                }
                w.u8(flags);
                if let Some(cl) = cluster {
                    w.str(cl);
                } else if cell.content != 0 {
                    w.u32(cell.content);
                }
                if st_idx != 0 {
                    w.u32(st_idx);
                }
                if lid != 0 {
                    w.u32(lid);
                }
            }
        });
    }
}

fn read_screen(
    r: &mut Reader<'_>,
    dst: &mut Screen,
    max_link_id: u32,
    expected_dims: Option<(usize, usize)>,
    expected_cols: usize,
    seen_row_ids: &mut std::collections::HashSet<u64>,
) -> Result<(usize, usize, u64), SnapshotError> {
    let cols = r.u32()? as usize;
    let rows = r.u32()? as usize;
    let max_sb = r.u32()? as usize;
    if cols == 0 || rows == 0 || cols > MAX_DIM || rows > MAX_DIM {
        return Err(err("snapshot screen dimensions out of range"));
    }
    if cols != expected_cols {
        return Err(err("snapshot screen width does not match tabstops width"));
    }
    if let Some((ec, er)) = expected_dims
        && (cols != ec || rows != er)
    {
        return Err(err("snapshot alternate screen dimensions do not match primary"));
    }
    let cx = (r.u32()? as usize).min(cols - 1);
    let cy = (r.u32()? as usize).min(rows - 1);
    let cstyle = r.style()?;
    let pending_wrap = r.bool()?;
    let saved_cursor = match r.u8()? {
        0 => None,
        1 => {
            let sx = (r.u32()? as usize).min(cols - 1);
            let sy = (r.u32()? as usize).min(rows - 1);
            let sstyle = r.style()?;
            let spw = r.bool()?;
            let sorigin = r.bool()?;
            let scs = r.charsets()?;
            Some(SavedCursor { x: sx, y: sy, style: sstyle, pending_wrap: spw, origin: sorigin, charsets: scs })
        }
        _ => return Err(err("invalid saved_cursor tag")),
    };
    let charsets = r.charsets()?;
    let scroll_top = (r.u32()? as usize).min(rows - 1);
    let scroll_bottom = (r.u32()? as usize).min(rows - 1).max(scroll_top);
    let left_margin = (r.u32()? as usize).min(cols - 1);
    let right_margin = (r.u32()? as usize).min(cols - 1).max(left_margin);

    let style_count = r.u32()? as usize;
    if style_count > 1_000_000 {
        return Err(err("snapshot style table too large"));
    }
    let mut styles = Vec::with_capacity(style_count);
    for _ in 0..style_count {
        styles.push(r.style()?);
    }

    let total = r.u32()? as usize;
    if total < rows || total > MAX_ROWS_PER_SCREEN || total > rows.saturating_add(max_sb) {
        return Err(err("snapshot row count out of range"));
    }
    if cols.checked_mul(total).is_none_or(|cells| cells > MAX_TOTAL_CELLS) {
        return Err(err("snapshot total cell count exceeds memory limit"));
    }

    // Reinitialize `dst` with exact dimensions & scrollback capacity.
    dst.reset_for_snapshot(cols, rows, max_sb);
    let mut max_row_id: u64 = 1;

    for row_idx in 0..total {
        let row_id = r.u64()?;
        if row_id == 0 || row_id == u64::MAX {
            return Err(err("snapshot row_id out of valid range"));
        }
        if !seen_row_ids.insert(row_id) {
            return Err(err("snapshot contains duplicate row_id"));
        }
        max_row_id = max_row_id.max(row_id);
        let rflags = r.u8()? & (RowFlags::WRAPPED | RowFlags::WRAP_CONTINUATION | RowFlags::BLANK);
        let semantic = match r.u8()? {
            0 => SemanticPrompt::Output,
            1 => SemanticPrompt::Prompt,
            2 => SemanticPrompt::PromptContinuation,
            3 => SemanticPrompt::Input,
            _ => return Err(err("invalid SemanticPrompt tag")),
        };
        let live = r.u16()? as usize;
        if live > cols {
            return Err(err("snapshot row live cells > cols"));
        }
        let mut decoded_cells: Vec<(Cell, Style, Option<String>, u32)> = Vec::with_capacity(live);
        for x in 0..live {
            let flags = r.u8()?;
            let wide = match flags & 0x3 {
                0 => WideTag::Narrow,
                1 => WideTag::Wide,
                2 => WideTag::WideTail,
                _ => WideTag::WideSpacerHead,
            };
            let protected = (flags & (1 << 2)) != 0;
            let has_style = (flags & (1 << 3)) != 0;
            let has_link = (flags & (1 << 4)) != 0;
            let is_cluster = (flags & (1 << 5)) != 0;
            let has_scalar = (flags & (1 << 6)) != 0;
            let (content, cluster) = if is_cluster {
                (0u32, Some(r.string(256)?))
            } else if has_scalar {
                (r.u32()?, None)
            } else {
                (0u32, None)
            };
            let st = if has_style {
                let idx = r.u32()? as usize;
                if idx == 0 || idx > styles.len() {
                    return Err(err("snapshot style index out of range"));
                }
                styles[idx - 1]
            } else {
                Style::default()
            };
            let lid = if has_link {
                let id = r.u32()?;
                if id > max_link_id { 0 } else { id }
            } else {
                0
            };
            if wide == WideTag::Wide && x + 1 >= cols {
                return Err(err("snapshot Wide cell in last column"));
            }
            if wide == WideTag::WideTail {
                let prev_wide = decoded_cells.last().is_some_and(|(c, _, _, _)| c.wide_tag() == WideTag::Wide);
                if !prev_wide {
                    return Err(err("snapshot orphan WideTail cell"));
                }
            }
            let meta = (wide as u16)
                | if lid != 0 { Cell::HAS_HYPERLINK } else { 0 }
                | if protected { Cell::PROTECTED } else { 0 };
            let cell = Cell { content: if cluster.is_some() { 0 } else { content }, style_id: 0, meta };
            decoded_cells.push((cell, st, cluster, lid));
        }
        // Verify every Wide head is immediately followed by a WideTail (`V3`).
        for x in 0..decoded_cells.len() {
            if decoded_cells[x].0.wide_tag() == WideTag::Wide {
                let next_tail = decoded_cells.get(x + 1).is_some_and(|(c, _, _, _)| c.wide_tag() == WideTag::WideTail);
                if !next_tail {
                    return Err(err("snapshot Wide head without WideTail"));
                }
            }
        }
        dst.write_snapshot_row(row_idx, total, row_id, rflags, semantic, &decoded_cells);
    }

    dst.cursor = Cursor { x: cx, y: cy, style: cstyle, pending_wrap };
    dst.saved_cursor = saved_cursor;
    dst.charsets = charsets;
    dst.scroll_top = scroll_top;
    dst.scroll_bottom = scroll_bottom;
    dst.left_margin = left_margin;
    dst.right_margin = right_margin;
    Ok((cols, rows, max_row_id))
}

/// Encode `term` and `stream` (including unfinished continuation bytes) into a binary snapshot.
pub fn encode_snapshot(term: &Terminal, stream: &Stream) -> Vec<u8> {
    let mut w = Writer::new();
    w.buf.extend_from_slice(MAGIC);
    w.u16(VERSION);
    w.u8(match term.active {
        ActiveScreen::Primary => 0,
        ActiveScreen::Alternate => 1,
    });
    let (m_vals, m_saved) = term.modes.raw_bits();
    w.u64(m_vals);
    w.u64(m_saved);

    // Tabstops
    let cols = term.cols();
    w.u32(cols as u32);
    for c in 0..cols {
        w.bool(term.tabstops.get(c));
    }

    // Palette + overrides + dynamic colors
    for i in 0..256 {
        w.rgb(term.palette[i]);
        w.bool(term.palette_overrides[i]);
    }
    w.rgb(term.default_fg);
    w.rgb(term.default_bg);
    w.bool(term.foreground_override);
    w.bool(term.background_override);
    w.opt_rgb(term.cursor_color);
    w.u8(match term.cursor_style {
        CursorStyle::Default => 0,
        CursorStyle::BlinkingBlock => 1,
        CursorStyle::SteadyBlock => 2,
        CursorStyle::BlinkingUnderline => 3,
        CursorStyle::SteadyUnderline => 4,
        CursorStyle::BlinkingBar => 5,
        CursorStyle::SteadyBar => 6,
    });
    w.str(&term.title);
    w.str(&term.pwd);
    w.u8(match term.mouse_tracking {
        MouseTracking::Off => 0,
        MouseTracking::X10 => 1,
        MouseTracking::Normal => 2,
        MouseTracking::Button => 3,
        MouseTracking::Any => 4,
    });
    w.u8(match term.mouse_format {
        MouseFormat::X10 => 0,
        MouseFormat::Utf8 => 1,
        MouseFormat::Sgr => 2,
        MouseFormat::Urxvt => 3,
        MouseFormat::SgrPixels => 4,
    });
    w.u8(term.modify_other_keys);
    w.u8(term.kitty_flags_primary.len().min(MAX_KITTY_STACK) as u8);
    for &f in term.kitty_flags_primary.iter().take(MAX_KITTY_STACK) {
        w.u8(f);
    }
    w.u8(term.kitty_flags_alternate.len().min(MAX_KITTY_STACK) as u8);
    for &f in term.kitty_flags_alternate.iter().take(MAX_KITTY_STACK) {
        w.u8(f);
    }

    // Hyperlinks
    w.u32(term.hyperlinks.len() as u32);
    for uri in &term.hyperlinks {
        w.str(uri);
    }
    w.u32(term.current_hyperlink_id());
    // REP state (`CSI n b`, `V8`)
    match term.previous_printed_codepoint() {
        None => w.u8(0),
        Some(cp) => {
            w.u8(1);
            w.u32(cp);
        }
    }

    // Screens
    write_screen(&mut w, &term.primary);
    write_screen(&mut w, &term.alternate);

    // Unfinished stream continuation bytes
    w.bytes(stream.continuation_bytes());
    w.buf
}

/// Decode a snapshot produced by [`encode_snapshot`] into a live `(Terminal, Stream)`.
pub fn decode_snapshot(data: &[u8], continuation_max: usize) -> Result<(Terminal, Stream), SnapshotError> {
    let mut r = Reader::new(data);
    if r.take(8)? != MAGIC {
        return Err(err("not a g3d-vt snapshot"));
    }
    let ver = r.u16()?;
    if ver != VERSION {
        return Err(err(format!("unsupported snapshot version {ver}")));
    }
    let active = match r.u8()? {
        0 => ActiveScreen::Primary,
        1 => ActiveScreen::Alternate,
        _ => return Err(err("invalid active screen tag")),
    };
    let m_vals = r.u64()?;
    let m_saved = r.u64()?;

    let ts_cols = r.u32()? as usize;
    if ts_cols == 0 || ts_cols > MAX_DIM {
        return Err(err("invalid tabstops width"));
    }
    let mut ts_bits = Vec::with_capacity(ts_cols);
    for _ in 0..ts_cols {
        ts_bits.push(r.bool()?);
    }

    let mut term = Terminal::with_scrollback(ts_cols, 1, 0);
    term.active = active;
    term.modes = ModeState::from_raw_bits(m_vals, m_saved);
    term.tabstops.clear_all();
    for (c, on) in ts_bits.into_iter().enumerate() {
        if on {
            term.tabstops.set(c);
        }
    }

    for i in 0..256 {
        term.palette[i] = r.rgb()?;
        term.palette_overrides[i] = r.bool()?;
    }
    term.default_fg = r.rgb()?;
    term.default_bg = r.rgb()?;
    term.foreground_override = r.bool()?;
    term.background_override = r.bool()?;
    term.cursor_color = r.opt_rgb()?;
    term.cursor_style = match r.u8()? {
        0 => CursorStyle::Default,
        1 => CursorStyle::BlinkingBlock,
        2 => CursorStyle::SteadyBlock,
        3 => CursorStyle::BlinkingUnderline,
        4 => CursorStyle::SteadyUnderline,
        5 => CursorStyle::BlinkingBar,
        6 => CursorStyle::SteadyBar,
        _ => return Err(err("invalid cursor_style tag")),
    };
    term.title = r.string(MAX_STRING_BYTES)?;
    term.pwd = r.string(MAX_STRING_BYTES)?;
    term.mouse_tracking = match r.u8()? {
        0 => MouseTracking::Off,
        1 => MouseTracking::X10,
        2 => MouseTracking::Normal,
        3 => MouseTracking::Button,
        4 => MouseTracking::Any,
        _ => return Err(err("invalid mouse_tracking tag")),
    };
    term.mouse_format = match r.u8()? {
        0 => MouseFormat::X10,
        1 => MouseFormat::Utf8,
        2 => MouseFormat::Sgr,
        3 => MouseFormat::Urxvt,
        4 => MouseFormat::SgrPixels,
        _ => return Err(err("invalid mouse_format tag")),
    };
    term.modify_other_keys = r.u8()?.min(2);
    let kp_len = r.u8()? as usize;
    if kp_len > MAX_KITTY_STACK {
        return Err(err("kitty primary stack too deep"));
    }
    for _ in 0..kp_len {
        term.kitty_flags_primary.push(r.u8()?);
    }
    let ka_len = r.u8()? as usize;
    if ka_len > MAX_KITTY_STACK {
        return Err(err("kitty alternate stack too deep"));
    }
    for _ in 0..ka_len {
        term.kitty_flags_alternate.push(r.u8()?);
    }

    let link_count = r.u32()? as usize;
    if link_count > MAX_LINKS {
        return Err(err("snapshot hyperlink count out of range"));
    }
    term.hyperlinks.reserve(link_count);
    for _ in 0..link_count {
        term.hyperlinks.push(r.string(MAX_STRING_BYTES)?);
    }
    term.rebuild_hyperlink_index();
    let cur_link = r.u32()?;
    term.set_current_hyperlink_id(cur_link);
    let prev_printed = match r.u8()? {
        0 => None,
        1 => Some(r.u32()?),
        _ => return Err(err("invalid previous_printed tag")),
    };
    term.set_previous_printed_codepoint(prev_printed);

    let mut seen_row_ids = std::collections::HashSet::new();
    let (p_cols, p_rows, max_id_p) =
        read_screen(&mut r, &mut term.primary, link_count as u32, None, ts_cols, &mut seen_row_ids)?;
    let (_, _, max_id_a) = read_screen(
        &mut r,
        &mut term.alternate,
        link_count as u32,
        Some((p_cols, p_rows)),
        ts_cols,
        &mut seen_row_ids,
    )?;
    term.advance_row_counters(max_id_p.max(max_id_a).saturating_add(1), 2);

    let cont = r.bytes(MAX_STRING_BYTES)?;
    if r.pos != r.data.len() {
        return Err(err("trailing bytes in snapshot"));
    }
    let mut stream = Stream::new();
    stream.set_continuation_max_bytes(continuation_max);
    if !cont.is_empty() {
        // Re-enter the unfinished escape/UTF-8 sequence cleanly (suppressed outbound/events).
        let prev_passive = term.passive;
        term.passive = true;
        stream.process(cont, &mut term);
        term.passive = prev_passive;
        term.events.clear();
    }
    term.dirty = true;
    term.all_rows_dirty = true;
    Ok((term, stream))
}
