//! Pure-Rust frozen golden regression suite for `g3d-vt` (Wave 4 Stage 3).
//!
//! Verifies all 53 frozen goldens in `tests/fixtures/frozen_goldens.txt` (generated and
//! certified 0-mismatch against `libghostty-vt 1.0.1` prior to Zig removal):
//! - All 29 `vt-conf` fixtures + all 10 `wall-replay` fixtures (39 total).
//! - 10 curated op-family, PTY query (`DA1`/`DA2`/`DSR`/`CPR`/`DECXCPR`/`DECRQM`/Kitty),
//!   `DECRQSS` valid+security, full SGR + OSC 8, UAX #29 cluster (mode 2027 on/off), and
//!   scrollback `DL`/`IL`/`SU`/`SD`/`DECSTBM` streams.
//! - 4 multi-step resize & reflow sequences (`R1` `sb=0`, `R2` off-top `pending_wrap`,
//!   scrollback + `DECSC` roundtrip, post-`DL` shrink to `1x1` and regrow).
//! - Also verifies chunk-split byte feeding (`1`-byte and `7`-byte chunks) produces identical
//!   snapshots, and verifies `format_rows` + binary `encode_snapshot`/`decode_snapshot` roundtrips.

use std::fmt::Write as _;
use std::path::Path;

use g3d_vt::term::page::WideTag;
use g3d_vt::term::style::{Style, StyleColor, StyleFlags, Underline};
use g3d_vt::{
    ActiveScreen, FormatExtras, FormatKind, FormatOptions, Mode as G3dMode, Stream, Terminal, decode_snapshot,
    encode_snapshot, format_rows,
};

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

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormCell {
    text: String,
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
    cells: Vec<Vec<NormCell>>,
    wrapped: Vec<bool>,
    cursor: (u16, u16),
    cursor_visible: bool,
    modes: NormModes,
}

fn norm_color(c: StyleColor) -> NormColor {
    match c {
        StyleColor::None => NormColor::Default,
        StyleColor::Palette(i) => NormColor::Palette(i),
        StyleColor::Rgb(rgb) => NormColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn norm_style(s: Style) -> NormStyle {
    let f = s.flags;
    NormStyle {
        fg: norm_color(s.fg_color),
        bg: norm_color(s.bg_color),
        ul_color: norm_color(s.underline_color),
        bold: f.has(StyleFlags::BOLD),
        faint: f.has(StyleFlags::FAINT),
        italic: f.has(StyleFlags::ITALIC),
        blink: f.has(StyleFlags::BLINK),
        inverse: f.has(StyleFlags::INVERSE),
        invisible: f.has(StyleFlags::INVISIBLE),
        strikethrough: f.has(StyleFlags::STRIKETHROUGH),
        overline: f.has(StyleFlags::OVERLINE),
        underline: match f.underline() {
            Underline::None => NormUnderline::None,
            Underline::Single => NormUnderline::Single,
            Underline::Double => NormUnderline::Double,
            Underline::Curly => NormUnderline::Curly,
            Underline::Dotted => NormUnderline::Dotted,
            Underline::Dashed => NormUnderline::Dashed,
        },
    }
}

fn snapshot_g3d(term: &Terminal, cols: u16, rows: u16) -> NormSnapshot {
    let screen = term.screen();
    let mut grid = Vec::with_capacity(usize::from(rows));
    let mut wrapped = Vec::with_capacity(usize::from(rows));
    for y in 0..usize::from(rows) {
        let rv = screen.viewport_row(y);
        wrapped.push(rv.wrapped());
        let mut row_cells = Vec::with_capacity(usize::from(cols));
        for (x, &cell) in rv.cells().iter().enumerate().take(usize::from(cols)) {
            let wide = cell.wide_tag();
            let width = wide.display_width();
            let style = norm_style(rv.style(cell.style_id));
            let text = if wide == WideTag::WideTail || wide == WideTag::WideSpacerHead || cell.content == 0 {
                String::new()
            } else if let Some(cl) = rv.cluster(cell.content) {
                cl.to_owned()
            } else if cell.content == u32::from(b' ') {
                String::new()
            } else {
                char::from_u32(cell.content).map(|c| c.to_string()).unwrap_or_default()
            };
            let hyperlink = if cell.has_hyperlink() {
                let lid = rv.hyperlink_id(x);
                term.hyperlink_uri(lid).map(str::to_owned)
            } else {
                None
            };
            row_cells.push(NormCell { text, width, style, hyperlink });
        }
        grid.push(row_cells);
    }
    let m = |mode: G3dMode| term.modes.get(mode);
    let cursor_visible = m(G3dMode::CursorVisible);
    let modes = NormModes {
        alt_screen: term.active == ActiveScreen::Alternate,
        origin: m(G3dMode::Origin),
        wraparound: m(G3dMode::Wraparound),
        cursor_visible,
        reverse_wrap: m(G3dMode::ReverseWrap),
        left_right_margin: m(G3dMode::EnableLeftAndRightMargin),
        bracketed_paste: m(G3dMode::BracketedPaste),
        sync_output: m(G3dMode::SynchronizedOutput),
        grapheme_cluster: m(G3dMode::GraphemeCluster),
        insert: m(G3dMode::Insert),
        linefeed: m(G3dMode::Linefeed),
        kitty_flags: term.kitty_flags(),
    };
    NormSnapshot {
        cells: grid,
        wrapped,
        cursor: (screen.cursor.x as u16, screen.cursor.y as u16),
        cursor_visible,
        modes,
    }
}

fn scrollback_row_text(term: &Terminal, sb_y: usize) -> String {
    let rv = term.screen().scrollback_row(sb_y);
    let mut s = String::new();
    for &cell in rv.cells() {
        match cell.wide_tag() {
            WideTag::WideTail => continue,
            WideTag::WideSpacerHead => s.push(' '),
            WideTag::Narrow | WideTag::Wide => {
                if let Some(cl) = rv.cluster(cell.content) {
                    s.push_str(cl);
                } else if cell.content == 0 {
                    s.push(' ');
                } else {
                    s.push(char::from_u32(cell.content).unwrap_or('\u{FFFD}'));
                }
            }
        }
    }
    s.trim_end().to_owned()
}

fn fnv1a_step(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
}

fn hash_color(h1: &mut u64, h2: &mut u64, c: NormColor) {
    let tag: [u8; 4] = match c {
        NormColor::Default => [0, 0, 0, 0],
        NormColor::Palette(i) => [1, i, 0, 0],
        NormColor::Rgb(r, g, b) => [2, r, g, b],
    };
    fnv1a_step(h1, &tag);
    fnv1a_step(h2, &[tag[3], tag[2], tag[1], tag[0]]);
}

fn digest_snapshot(snap: &NormSnapshot, pty: &[u8], sb: &[String]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    fnv1a_step(&mut h1, &snap.cursor.0.to_le_bytes());
    fnv1a_step(&mut h1, &snap.cursor.1.to_le_bytes());
    fnv1a_step(&mut h1, &[u8::from(snap.cursor_visible), snap.modes.kitty_flags]);
    let m = &snap.modes;
    let mb: [u8; 11] = [
        m.alt_screen.into(),
        m.origin.into(),
        m.wraparound.into(),
        m.cursor_visible.into(),
        m.reverse_wrap.into(),
        m.left_right_margin.into(),
        m.bracketed_paste.into(),
        m.sync_output.into(),
        m.grapheme_cluster.into(),
        m.insert.into(),
        m.linefeed.into(),
    ];
    fnv1a_step(&mut h1, &mb);
    fnv1a_step(&mut h2, &mb);
    fnv1a_step(&mut h1, &(snap.cells.len() as u32).to_le_bytes());
    for (y, row) in snap.cells.iter().enumerate() {
        fnv1a_step(&mut h1, &[u8::from(snap.wrapped[y])]);
        fnv1a_step(&mut h2, &(y as u32).to_le_bytes());
        for c in row {
            fnv1a_step(&mut h1, &[c.width]);
            fnv1a_step(&mut h1, &(c.text.len() as u32).to_le_bytes());
            fnv1a_step(&mut h1, c.text.as_bytes());
            fnv1a_step(&mut h2, c.text.as_bytes());
            hash_color(&mut h1, &mut h2, c.style.fg);
            hash_color(&mut h1, &mut h2, c.style.bg);
            hash_color(&mut h1, &mut h2, c.style.ul_color);
            let ul = match c.style.underline {
                NormUnderline::None => 0u8,
                NormUnderline::Single => 1,
                NormUnderline::Double => 2,
                NormUnderline::Curly => 3,
                NormUnderline::Dotted => 4,
                NormUnderline::Dashed => 5,
            };
            let flags: u16 = u16::from(c.style.bold)
                | (u16::from(c.style.faint) << 1)
                | (u16::from(c.style.italic) << 2)
                | (u16::from(c.style.blink) << 3)
                | (u16::from(c.style.inverse) << 4)
                | (u16::from(c.style.invisible) << 5)
                | (u16::from(c.style.strikethrough) << 6)
                | (u16::from(c.style.overline) << 7)
                | (u16::from(ul) << 8);
            fnv1a_step(&mut h1, &flags.to_le_bytes());
            fnv1a_step(&mut h2, &flags.to_be_bytes());
            if let Some(u) = &c.hyperlink {
                fnv1a_step(&mut h1, &[1]);
                fnv1a_step(&mut h1, &(u.len() as u32).to_le_bytes());
                fnv1a_step(&mut h1, u.as_bytes());
                fnv1a_step(&mut h2, u.as_bytes());
            } else {
                fnv1a_step(&mut h1, &[0]);
            }
        }
    }
    fnv1a_step(&mut h1, &(pty.len() as u32).to_le_bytes());
    fnv1a_step(&mut h1, pty);
    fnv1a_step(&mut h2, pty);
    fnv1a_step(&mut h1, &(sb.len() as u32).to_le_bytes());
    for line in sb {
        fnv1a_step(&mut h1, &(line.len() as u32).to_le_bytes());
        fnv1a_step(&mut h1, line.as_bytes());
        fnv1a_step(&mut h2, line.as_bytes());
    }
    format!("{h1:016x}{h2:016x}")
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hex_decode(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "odd hex len");
    let mut out = Vec::with_capacity(hex.len() / 2);
    let b = hex.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let s = std::str::from_utf8(&b[i..i + 2]).unwrap();
        out.push(u8::from_str_radix(s, 16).unwrap());
    }
    out
}

/// Every frozen golden in `tests/fixtures/frozen_goldens.txt` (53 cases verified 0-mismatch
/// against `libghostty-vt 1.0.1`) matches bit-for-bit on cells, styles, hyperlinks, cursor,
/// modes, scrollback, wrapped bits, and PTY query replies.
#[test]
fn frozen_goldens_match_all_53_libghostty_certified_cases() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(manifest_dir.join("tests/fixtures/frozen_goldens.txt"))
        .expect("read frozen_goldens.txt");
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    assert!(!lines.is_empty() && lines.len().is_multiple_of(2), "malformed frozen_goldens.txt");

    let mut checked = 0usize;
    let mut seen_names = std::collections::HashSet::new();
    for pair in lines.as_chunks::<2>().0 {
        let case_parts: Vec<&str> = pair[0].split_whitespace().collect();
        assert_eq!(case_parts[0], "CASE");
        let name = case_parts[1];
        assert!(seen_names.insert(name), "duplicate golden case name `{name}`");
        let cols: u16 = case_parts[2].parse().unwrap();
        let rows: u16 = case_parts[3].parse().unwrap();
        let sb: usize = case_parts[4].parse().unwrap();
        let source = case_parts[5];
        let bytes = if let Some(rel) = source.strip_prefix("FILE:") {
            std::fs::read(manifest_dir.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
        } else if let Some(hex) = source.strip_prefix("HEX:") {
            hex_decode(hex)
        } else {
            panic!("unknown golden source: {source}");
        };
        let mut resizes: Vec<(u16, u16)> = Vec::new();
        if let Some(rs) = case_parts.get(6).and_then(|s| s.strip_prefix("RESIZE:")) {
            for item in rs.split(';') {
                let (c, r) = item.split_once(',').unwrap();
                resizes.push((c.parse().unwrap(), r.parse().unwrap()));
            }
        }

        let mut term = Terminal::with_scrollback(usize::from(cols), usize::from(rows), sb);
        let mut stream = Stream::new();
        stream.process(&bytes, &mut term);
        let pty = if name.starts_with("pty_") { term.take_outbound() } else { Vec::new() };
        let mut cur_c = cols;
        let mut cur_r = rows;
        for &(nc, nr) in &resizes {
            cur_c = nc;
            cur_r = nr;
            term.resize(usize::from(nc), usize::from(nr));
        }

        let snap = snapshot_g3d(&term, cur_c, cur_r);
        let sb_count = term.screen().scrollback_len();
        let sb_lines: Vec<String> = (0..sb_count).map(|i| scrollback_row_text(&term, i)).collect();
        let dig = digest_snapshot(&snap, &pty, &sb_lines);
        let wrap: String = snap.wrapped.iter().map(|&w| if w { '1' } else { '0' }).collect();
        let got_line = format!(
            "DIGEST {dig} cursor={},{},{} alt={} kitty={} sb={} pty={} wrap={wrap}",
            snap.cursor.0,
            snap.cursor.1,
            u8::from(snap.cursor_visible),
            u8::from(snap.modes.alt_screen),
            snap.modes.kitty_flags,
            sb_count,
            hex_encode(&pty),
        );
        assert_eq!(got_line, pair[1], "frozen golden mismatch on case `{name}`");

        // Also verify 7-byte and 1-byte chunked feeding match whole-buffer feeding (`V11`).
        for &chunk_size in &[7usize, 1usize] {
            if chunk_size == 1 && bytes.len() > 8192 {
                continue;
            }
            let mut t2 = Terminal::with_scrollback(usize::from(cols), usize::from(rows), sb);
            let mut s2 = Stream::new();
            for chunk in bytes.chunks(chunk_size) {
                s2.process(chunk, &mut t2);
            }
            let pty2 = if name.starts_with("pty_") { t2.take_outbound() } else { Vec::new() };
            for &(nc, nr) in &resizes {
                t2.resize(usize::from(nc), usize::from(nr));
            }
            let snap2 = snapshot_g3d(&t2, cur_c, cur_r);
            let sb2: Vec<String> = (0..t2.screen().scrollback_len()).map(|i| scrollback_row_text(&t2, i)).collect();
            assert_eq!(
                digest_snapshot(&snap2, &pty2, &sb2),
                dig,
                "{chunk_size}-byte chunked feeding diverged on `{name}`"
            );
        }

        checked += 1;
    }
    assert_eq!(checked, 53, "expected all 53 frozen goldens");
}

/// Live-vs-restored snapshot differential suite (`V1`, `V2`, `V8`): proves restored screens match
/// live screens across all erase ops (`2J/K/J/2K/1K/22J`), scroll recycling (`sb=0` & `sb>0`),
/// wide-char overwrites, `REP` (`CSI n b`), and 200 randomized continued-feeding + resize seeds.
#[test]
fn snapshot_restore_matches_live_across_erases_scroll_wide_rep_and_resize_fuzz() {
    let mk = |cols: usize, rows: usize, sb: usize, bytes: &[u8]| {
        let mut t = Terminal::with_scrollback(cols, rows, sb);
        let mut s = Stream::new();
        s.set_continuation_max_bytes(4096);
        s.process(bytes, &mut t);
        (t, s)
    };
    let restore = |t: &Terminal, s: &Stream| decode_snapshot(&encode_snapshot(t, s), 4096).expect("decode");

    // 1. All erase sequences after restore (V1).
    for erase in [
        &b"\x1b[2J"[..],
        b"\x1b[H\x1b[K",
        b"\x1b[H\x1b[J",
        b"\x1b[H\x1b[2K",
        b"\x1b[H\x1b[5X",
        b"\x1b[H\x1b[1K",
        b"\x1b[22J",
    ] {
        let (mut a, mut sa) = mk(20, 4, 100, b"hello\r\nworld");
        let (mut b, mut sb) = restore(&a, &sa);
        sa.process(erase, &mut a);
        sb.process(erase, &mut b);
        assert_eq!(snapshot_g3d(&b, 20, 4), snapshot_g3d(&a, 20, 4), "erase {:?}", String::from_utf8_lossy(erase));
        b.primary.assert_invariants();
    }

    // 2. Scroll recycling on both sb=0 and sb>0 after restore (V1/V2).
    for sbk in [0usize, 100] {
        let (mut a, mut sa) = mk(20, 4, sbk, b"\x1b[31mone\r\n\x1b[32mtwo\r\n\x1b[33mthree\r\n\x1b[34mfour");
        let (mut b, mut sb) = restore(&a, &sa);
        let post = b"\x1b[0m\r\n\r\n\r\n\r\n\r\n\r\nX";
        sa.process(post, &mut a);
        sb.process(post, &mut b);
        a.resize(12, 4);
        b.resize(12, 4);
        assert_eq!(snapshot_g3d(&b, 12, 4), snapshot_g3d(&a, 12, 4), "scroll+resize sb={sbk}");
        b.primary.assert_invariants();
    }

    // 3. Wide overwrite & REP (CSI n b) after restore (V1/V8).
    {
        let (mut a, mut sa) = mk(20, 2, 0, "漢字".as_bytes());
        let (mut b, mut sb) = restore(&a, &sa);
        assert!(b.screen().viewport_row(0).has_wide());
        sa.process(b"\x1b[Ha", &mut a);
        sb.process(b"\x1b[Ha", &mut b);
        assert_eq!(snapshot_g3d(&b, 20, 2), snapshot_g3d(&a, 20, 2));
        b.primary.assert_invariants();

        let (mut a, mut sa) = mk(20, 2, 10, b"Z");
        let (mut b, mut sb) = restore(&a, &sa);
        sa.process(b"\x1b[4b", &mut a);
        sb.process(b"\x1b[4b", &mut b);
        assert_eq!(snapshot_g3d(&b, 20, 2), snapshot_g3d(&a, 20, 2), "REP after restore");
    }

    // 4. 200-seed randomized live-vs-restored continued feeding + resize + ED 22 fuzz (V1/V2/V8).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }
    let ops: &[&[u8]] = &[
        b"abc",
        b"0123456789",
        "漢字".as_bytes(),
        b"\r\n",
        b"\x1b[31mR\x1b[0m",
        b"\x1b[42;1mG",
        b"\x1b[2J",
        b"\x1b[22J",
        b"\x1b[H\x1b[K",
        b"\x1b[1K",
        b"\x1b[2K",
        b"\x1b[J",
        b"\x1b[2M",
        b"\x1b[1L",
        b"\x1b[2X",
        b"\x1b[3b",
        b"\x1b[H",
        b"\x1b[2;3H",
        b"\x1b[?1049h",
        b"\x1b[?1049l",
        b"\x1b[?2027h",
        b"\x1b]8;;https://ex.test/1\x07L\x1b]8;;\x07",
    ];
    for seed in 1..=200u64 {
        let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        let cols = 3 + r.below(24);
        let rows = 2 + r.below(8);
        let sbk = [0usize, 5, 40][r.below(3)];
        let mut pre = Vec::new();
        for _ in 0..35 {
            pre.extend_from_slice(ops[r.below(ops.len())]);
        }
        let mut post = Vec::new();
        for _ in 0..45 {
            post.extend_from_slice(ops[r.below(ops.len())]);
        }
        let (c2, r2) = (2 + r.below(30), 2 + r.below(10));

        let (mut live, mut sl) = mk(cols, rows, sbk, &pre);
        let (mut rest, mut sr) = restore(&live, &sl);
        sl.process(&post, &mut live);
        sr.process(&post, &mut rest);
        assert_eq!(
            snapshot_g3d(&rest, cols as u16, rows as u16),
            snapshot_g3d(&live, cols as u16, rows as u16),
            "post-restore feed mismatch on seed {seed}"
        );
        live.resize(c2, r2);
        rest.resize(c2, r2);
        rest.primary.assert_invariants();
        rest.alternate.assert_invariants();
        assert_eq!(
            snapshot_g3d(&rest, c2 as u16, r2 as u16),
            snapshot_g3d(&live, c2 as u16, r2 as u16),
            "post-restore resize mismatch on seed {seed}"
        );
    }
}

/// Crafted snapshot validation (`V3`): rejects oversized cell counts (OOM amplification),
/// `max_scrollback == 0 && total > rows`, alt/primary or tabstop dimension mismatches,
/// `row_id == u64::MAX`, duplicate `row_id`s, and malformed `Wide` / `WideTail` tags.
#[test]
fn decode_snapshot_rejects_crafted_oversized_and_inconsistent_blobs() {
    fn screen_blob(cols: u32, rows: u32, max_sb: u32, total: u32, row_id: impl Fn(u32) -> u64) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [cols, rows, max_sb, 0, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[0, 0, 0, 0, 0]); // style
        b.push(0); // pending wrap
        b.push(0); // no saved cursor
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0xff]); // charsets
        for v in [0, rows - 1, 0, cols - 1] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes()); // styles
        b.extend_from_slice(&total.to_le_bytes());
        for i in 0..total {
            b.extend_from_slice(&row_id(i).to_le_bytes());
            b.extend_from_slice(&[0, 0, 0, 0]);
        }
        b
    }

    let base_for = |ts_cols: usize| -> Vec<u8> {
        let t = Terminal::with_scrollback(ts_cols, 1, 0);
        let snap = encode_snapshot(&t, &Stream::new());
        let needle: Vec<u8> = [ts_cols as u32, 1, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let pos = (1000..snap.len()).find(|&i| snap[i..].starts_with(&needle)).unwrap();
        snap[..pos].to_vec()
    };
    let craft = |ts_cols: usize, p: Vec<u8>, a: Vec<u8>| {
        let mut s = base_for(ts_cols);
        s.extend(p);
        s.extend(a);
        s.extend_from_slice(&0u32.to_le_bytes()); // empty continuation
        s
    };

    // 1. 16384x16384 OOM amplification (~2.1 GB from 198 KB blob).
    let oom = craft(
        16384,
        screen_blob(16384, 16384, 0, 16384, |i| u64::from(i) + 1),
        screen_blob(16384, 16384, 0, 16384, |i| u64::from(i) + 20000),
    );
    assert!(decode_snapshot(&oom, 4096).is_err(), "OOM blob must be rejected");

    // 2. sb=0 with total > rows.
    let sb0 =
        craft(10, screen_blob(10, 3, 0, 6, |i| u64::from(i) + 1), screen_blob(10, 3, 0, 3, |i| u64::from(i) + 10));
    assert!(decode_snapshot(&sb0, 4096).is_err(), "sb=0 total>rows must be rejected");

    // 3. Alt dims != primary dims.
    let alt_mismatch =
        craft(80, screen_blob(80, 24, 100, 24, |i| u64::from(i) + 1), screen_blob(10, 5, 0, 5, |i| u64::from(i) + 100));
    assert!(decode_snapshot(&alt_mismatch, 4096).is_err(), "alt!=primary dims must be rejected");

    // 4. Tabstop width != screen cols.
    let ts_mismatch = craft(
        2,
        screen_blob(80, 24, 100, 24, |i| u64::from(i) + 1),
        screen_blob(80, 24, 0, 24, |i| u64::from(i) + 100),
    );
    assert!(decode_snapshot(&ts_mismatch, 4096).is_err(), "tabstops!=cols must be rejected");

    // 5. row_id == u64::MAX (wrap-around).
    let max_id = craft(
        10,
        screen_blob(10, 3, 100, 3, |i| u64::MAX - u64::from(i)),
        screen_blob(10, 3, 0, 3, |i| u64::from(i) + 1),
    );
    assert!(decode_snapshot(&max_id, 4096).is_err(), "row_id u64::MAX must be rejected");

    // 6. Duplicate row_ids.
    let dup_id = craft(10, screen_blob(10, 3, 100, 3, |_| 7), screen_blob(10, 3, 0, 3, |_| 7));
    assert!(decode_snapshot(&dup_id, 4096).is_err(), "duplicate row_ids must be rejected");

    // 7. Malformed Wide cell without WideTail.
    let mut bad_wide_p = screen_blob(4, 1, 0, 0, |_| 1);
    let len = bad_wide_p.len();
    bad_wide_p[len - 4..].copy_from_slice(&1u32.to_le_bytes()); // total = 1
    bad_wide_p.extend_from_slice(&1u64.to_le_bytes()); // row_id = 1
    bad_wide_p.extend_from_slice(&[0u8, 0u8]); // flags, semantic
    bad_wide_p.extend_from_slice(&1u16.to_le_bytes()); // live = 1 cell
    bad_wide_p.push(1u8 | (1 << 6)); // WideTag::Wide + scalar, with no WideTail following
    bad_wide_p.extend_from_slice(&(u32::from('漢')).to_le_bytes());
    let bad_wide = craft(4, bad_wide_p, screen_blob(4, 1, 0, 1, |_| 2));
    assert!(decode_snapshot(&bad_wide, 4096).is_err(), "Wide without WideTail must be rejected");
}

/// Live VT formatter fidelity (`V7`): mode 2027 emitted before ZWJ cluster content, trailing
/// `WideSpacerHead` kept when next row no longer starts with a wide head, and active last-DECSET
/// mouse tracking/format reproduced accurately even when multiple mouse mode bits are set.
#[test]
fn format_rows_reproduces_mode_2027_zwj_overwritten_wide_wrap_and_mouse_priority() {
    // 1. Mode 2027 + ZWJ family emoji on 10 columns + two more lines.
    {
        let mut src = Terminal::with_scrollback(10, 3, 50);
        let mut s = Stream::new();
        s.process(
            "\x1b[?2027habcdefg\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\r\nsecond\r\nthird".as_bytes(),
            &mut src,
        );
        let total = src.screen().total_rows();
        let vt = format_rows(&src, total - src.rows(), total - 1, FormatOptions::vt(false, true, FormatExtras::ALL));
        let mut dst = Terminal::with_scrollback(10, 3, 50);
        Stream::new().process(&vt, &mut dst);
        assert_eq!(snapshot_g3d(&dst, 10, 3), snapshot_g3d(&src, 10, 3));
    }

    // 2. 5 columns: `abcd漢` wraps leaving spacer head at col 4, then `ESC[2;1Hxy` overwrites row 1.
    {
        let mut src = Terminal::with_scrollback(5, 2, 0);
        let mut s = Stream::new();
        s.process("abcd\u{6F22}\x1b[2;1Hxy".as_bytes(), &mut src);
        let vt = format_rows(&src, 0, 1, FormatOptions::vt(false, true, FormatExtras::ALL));
        let mut dst = Terminal::with_scrollback(5, 2, 0);
        Stream::new().process(&vt, &mut dst);
        assert_eq!(snapshot_g3d(&dst, 5, 2), snapshot_g3d(&src, 5, 2));
    }

    // 3. Multi-bit mouse tracking & format last-DECSET-wins fidelity.
    for seq in [&b"\x1b[?1000h\x1b[?1015h\x1b[?1006h"[..], b"\x1b[?1003h\x1b[?1000h\x1b[?1006h"] {
        let mut src = Terminal::with_scrollback(20, 4, 0);
        Stream::new().process(seq, &mut src);
        let vt = format_rows(&src, 0, 3, FormatOptions::vt(false, true, FormatExtras::ALL));
        let mut dst = Terminal::with_scrollback(20, 4, 0);
        Stream::new().process(&vt, &mut dst);
        assert_eq!(dst.mouse_tracking, src.mouse_tracking, "tracking mismatch for {:?}", String::from_utf8_lossy(seq));
        assert_eq!(dst.mouse_format, src.mouse_format, "format mismatch for {:?}", String::from_utf8_lossy(seq));
    }
}

/// Binary snapshot codec round-trips complete terminal state (scrollback, styles, clusters,
/// OSC 8 hyperlinks, alt screen, modes, saved modes, margins, colors, title, pwd, Kitty stack,
/// modifyOtherKeys, and in-flight stream continuation bytes) without loss.
#[test]
fn binary_snapshot_roundtrips_full_terminal_and_continuation_state() {
    let mut term = Terminal::with_scrollback(32, 6, 100);
    let mut stream = Stream::new();
    stream.set_continuation_max_bytes(4096);

    let feed = concat!(
        "\x1b]2;snap title\x07\x1b]7;file://host/work\x1b\\",
        "\x1b]4;1;#123456\x07\x1b]10;#abcdef\x07\x1b]11;#010203\x07\x1b]12;#fedcba\x07",
        "H0\r\nH1\r\nH2\r\nH3\r\n",
        "\x1b[1;3;4:3;38;2;200;100;50;58:5:9mStyled\x1b[0m ",
        "\x1b]8;;https://example.test/snap\x07Link\x1b]8;;\x07 ",
        "\x1b[?2027h\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} \u{6F22}\r\n",
        "\x1b[?2004h\x1b[?1h\x1b[>5u\x1b[>4;2m\x1b[4 q",
        "\x1b[38;2;255;" // unfinished CSI sequence retained in continuation buffer
    );
    stream.process(feed.as_bytes(), &mut term);
    assert_eq!(stream.continuation_bytes(), b"\x1b[38;2;255;");

    let bytes = encode_snapshot(&term, &stream);
    let (mut restored, mut rstream) = decode_snapshot(&bytes, 4096).expect("decode_snapshot");
    assert_eq!(rstream.continuation_bytes(), b"\x1b[38;2;255;");

    // Finish the split truecolor CSI on both original and restored terminals and verify identity.
    stream.process(b"128;64mTAIL", &mut term);
    rstream.process(b"128;64mTAIL", &mut restored);

    assert_eq!(snapshot_g3d(&restored, 32, 6), snapshot_g3d(&term, 32, 6));
    assert_eq!(restored.title, term.title);
    assert_eq!(restored.pwd, term.pwd);
    assert_eq!(restored.default_fg, term.default_fg);
    assert_eq!(restored.default_bg, term.default_bg);
    assert_eq!(restored.cursor_color, term.cursor_color);
    assert_eq!(restored.palette[1], term.palette[1]);
    assert_eq!(restored.cursor_style, term.cursor_style);
    assert_eq!(restored.modify_other_keys, 2);
    assert_eq!(restored.screen().scrollback_len(), term.screen().scrollback_len());
    for i in 0..term.screen().scrollback_len() {
        assert_eq!(scrollback_row_text(&restored, i), scrollback_row_text(&term, i));
    }

    // Corrupt / truncated inputs return Err without panicking.
    assert!(decode_snapshot(b"BAD", 4096).is_err());
    assert!(decode_snapshot(&bytes[..bytes.len() / 2], 4096).is_err());
}

/// Pure-Rust `format_rows` VT replay reproduces cells, styles, soft-wraps, alt screen, modes,
/// cursor, and OSC 7 pwd on a fresh viewer terminal.
#[test]
fn format_rows_vt_replay_reproduces_grid_styles_and_modes() {
    let mut src = Terminal::with_scrollback(40, 8, 50);
    let mut s = Stream::new();
    s.process(
        b"\x1b]7;file://host/dir\x1b\\\x1b[?2004h\x1b[?1h\x1b[32mhello \x1b[1mworld\x1b[0m\r\n\x1b[4;10Hcursor",
        &mut src,
    );
    let total = src.screen().total_rows();
    let vt = format_rows(&src, total - src.rows(), total - 1, FormatOptions::vt(false, true, FormatExtras::ALL));
    let mut dst = Terminal::with_scrollback(40, 8, 50);
    let mut ds = Stream::new();
    ds.process(&vt, &mut dst);
    assert_eq!(snapshot_g3d(&dst, 40, 8), snapshot_g3d(&src, 40, 8));
    assert_eq!(dst.pwd, "file://host/dir");

    let plain = format_rows(
        &dst,
        0,
        dst.rows() - 1,
        FormatOptions { kind: FormatKind::Plain, trim: true, unwrap: false, extras: FormatExtras::NONE },
    );
    assert!(String::from_utf8_lossy(&plain).contains("hello world"));
}

/// Regression: `format_rows` VT repaint (`trim: false`, `unwrap: true`) MUST preserve unwritten
/// empty cells (`content == 0`, both default and BCE background-only) without turning them into
/// literal `0x20` spaces, while keeping explicit spaces and soft-wrap continuations exact.
#[test]
fn format_rows_vt_preserves_unwritten_empty_cells_and_bce_and_soft_wraps() {
    let mut src = Terminal::with_scrollback(20, 6, 20);
    let mut s = Stream::new();
    // Row 0: explicit 'A', explicit space, CUF(3) -> cols 2..5 unwritten (content == 0), 'B',
    //        cols 6..20 trailing unwritten (content == 0).
    // Row 1: BCE blue ECH(3) at col 0..3 (content == 0, bg=Palette(4)), 'X' at col 3,
    //        trailing explicit space at col 4, then BCE red EL(0) to end of row (content == 0, bg=Palette(1)).
    // Row 2->3: soft-wrapped row with interior unwritten gap (col 0='P', CUF(18) -> col 19, 'QR' wraps 'R' to row 3).
    // Row 4->5: soft-wrapped row ending with a WideSpacerHead before a wide CJK char on row 5.
    s.process(
        concat!(
            "A \x1b[3CB\r\n",
            "\x1b[44m\x1b[3X\x1b[3C\x1b[0mX \x1b[41m\x1b[K\x1b[0m\r\n",
            "P\x1b[18CQR\r\n",
            "0123456789abcdefghi你\x1b[6;3H",
        )
        .as_bytes(),
        &mut src,
    );

    let vt = format_rows(&src, 0, src.rows() - 1, FormatOptions::vt(false, true, FormatExtras::ALL));
    let mut dst = Terminal::with_scrollback(20, 6, 20);
    let mut ds = Stream::new();
    ds.process(&vt, &mut dst);

    assert_eq!(snapshot_g3d(&dst, 20, 6), snapshot_g3d(&src, 20, 6));

    // Row 0: explicit space at col 1 stays 0x20; interior gap cols 2..5 and trailing cols 6..20 stay content == 0.
    let r0 = dst.primary.viewport_row(0);
    assert_eq!(r0.cells()[0].content, u32::from(b'A'));
    assert_eq!(r0.cells()[1].content, u32::from(b' '));
    for c in 2..5 {
        assert_eq!(r0.cells()[c].content, 0, "row 0 col {c} must stay unwritten (content == 0)");
    }
    assert_eq!(r0.cells()[5].content, u32::from(b'B'));
    for c in 6..20 {
        assert_eq!(r0.cells()[c].content, 0, "row 0 trailing col {c} must stay unwritten (content == 0)");
    }

    // Row 1: BCE blue ECH cols 0..3 stay content == 0 with bg=Palette(4); col 4 stays explicit space;
    //        trailing BCE red EL cols 5..20 stay content == 0 with bg=Palette(1).
    let r1 = dst.primary.viewport_row(1);
    for c in 0..3 {
        assert_eq!(r1.cells()[c].content, 0, "row 1 BCE col {c} must stay content == 0");
        assert_eq!(r1.style(r1.cells()[c].style_id).bg_color, StyleColor::Palette(4));
    }
    assert_eq!(r1.cells()[3].content, u32::from(b'X'));
    assert_eq!(r1.cells()[4].content, u32::from(b' '));
    for c in 5..20 {
        assert_eq!(r1.cells()[c].content, 0, "row 1 trailing BCE col {c} must stay content == 0");
        assert_eq!(r1.style(r1.cells()[c].style_id).bg_color, StyleColor::Palette(1));
    }

    // Row 2->3: interior unwritten gap stays content == 0 AND soft-wrap carries 'R' onto row 3.
    let r2 = dst.primary.viewport_row(2);
    let r3 = dst.primary.viewport_row(3);
    assert!(r2.wrapped(), "row 2 must remain soft-wrapped");
    assert_eq!(r2.cells()[0].content, u32::from(b'P'));
    for c in 1..19 {
        assert_eq!(r2.cells()[c].content, 0, "row 2 interior col {c} must stay content == 0");
    }
    assert_eq!(r2.cells()[19].content, u32::from(b'Q'));
    assert_eq!(r3.cells()[0].content, u32::from(b'R'));
    assert_eq!(r3.cells()[1].content, 0);

    // Row 4->5: soft-wrapped row with trailing WideSpacerHead still wraps wide CJK onto row 5.
    let r4 = dst.primary.viewport_row(4);
    let r5 = dst.primary.viewport_row(5);
    assert!(r4.wrapped(), "row 4 must remain soft-wrapped");
    assert_eq!(r5.cells()[0].content, u32::from('你'));
    assert_eq!(dst.primary.cursor.x, 2);
    assert_eq!(dst.primary.cursor.y, 5);
}

/// Regression (`D1`): when a soft-wrapped row leaves the viewer in `pending_wrap`, a continuation
/// row that starts unwritten (all-blank, leading CUF gap, leading BCE ECH, or trailing
/// `WideSpacerHead` followed by an erased continuation) must still advance onto the continuation
/// row without clobbering the wrapped row's last cell or shifting later rows up by one.
#[test]
fn format_rows_vt_preserves_pending_wrap_when_continuation_row_starts_unwritten() {
    let cases: &[(&str, &[u8])] = &[
        ("A_leading_cuf", b"0123456789K\r\x1b[X\x1b[CZ\r\nnext"),
        ("B_blank_continuation", b"0123456789K\r\x1b[K\r\nnext\r\nlast"),
        ("C_bce_full_continuation", b"0123456789K\r\x1b[44m\x1b[K\x1b[0m\r\nnext"),
        ("D_bce_partial_plus_cuf", b"0123456789K\r\x1b[44m\x1b[2X\x1b[0m\x1b[2CZ\r\nnext"),
        ("E_backspace_el", b"0123456789K\x08\x1b[K\r\nnext"),
        ("H_blank_last_row", b"0123456789K\x08\x1b[K"),
        ("J_spacer_head_erased_continuation", "012345678你\r\x1b[K\r\nnext".as_bytes()),
    ];
    for &(name, input) in cases {
        for trim in [false, true] {
            let mut src = Terminal::with_scrollback(10, 5, 20);
            let mut s = Stream::new();
            s.process(input, &mut src);

            let vt = format_rows(&src, 0, src.rows() - 1, FormatOptions::vt(trim, true, FormatExtras::ALL));
            let mut dst = Terminal::with_scrollback(10, 5, 20);
            let mut ds = Stream::new();
            ds.process(&vt, &mut dst);

            assert_eq!(
                snapshot_g3d(&dst, 10, 5),
                snapshot_g3d(&src, 10, 5),
                "pending-wrap continuation mismatch on {name} (trim={trim}), vt={:?}",
                String::from_utf8_lossy(&vt),
            );
            // Also verify col 0 of row 1 kept content == 0 on every case where src had content == 0.
            let src_r1 = src.primary.viewport_row(1);
            let dst_r1 = dst.primary.viewport_row(1);
            for col in 0..10 {
                if src_r1.cells()[col].content == 0 {
                    assert_eq!(
                        dst_r1.cells()[col].content,
                        0,
                        "{name} (trim={trim}) row 1 col {col} turned unwritten cell into space"
                    );
                }
            }
        }
    }
}

/// Regression (`C1`): byte-budget widening under `?7l` (`resize_clamped`) lowers
/// `primary.max_scrollback`, and MUST prune excess scrollback rows (including down to
/// `max_scrollback == 0`) so `encode_snapshot` / `decode_snapshot` always round-trip cleanly.
#[test]
fn byte_budget_clamped_widen_and_zero_cap_prunes_scrollback_for_snapshot_decode() {
    // Case 1: Opus C1 repro — 80x24, 200 KB budget, 2,000 lines, `?7l`, widen to 200x50.
    {
        let mut term = Terminal::new(80, 24);
        term.set_scrollback_max_bytes(200_000);
        let mut stream = Stream::new();
        for i in 0..2_000usize {
            let line = format!("line-{i:04} padded history row\r\n");
            stream.process(line.as_bytes(), &mut term);
        }
        stream.process(b"\x1b[?7l", &mut term);
        let evicted_anchor = term.primary.screen_row(0).row_id();
        let kept_anchor = term.primary.viewport_row(0).row_id();
        let mut anchors = [evicted_anchor, kept_anchor];
        term.resize_tracking_rows(200, 50, &mut anchors);

        assert!(
            term.primary.scrollback_len() <= term.primary.max_scrollback,
            "clamped widen must prune scrollback ({} <= {})",
            term.primary.scrollback_len(),
            term.primary.max_scrollback
        );
        assert_eq!(anchors[0], 0, "evicted anchor must be cleared to 0");
        assert_ne!(anchors[1], 0, "surviving viewport anchor must remain tracked");
        term.primary.assert_invariants();

        let snap = encode_snapshot(&term, &stream);
        let (decoded, _) = decode_snapshot(&snap, 4096).expect("C1 snapshot must decode cleanly");
        assert_eq!(snapshot_g3d(&decoded, 200, 50), snapshot_g3d(&term, 200, 50));
    }

    // Case 2: Tiny byte budget where widening drops `max_scrollback` all the way to 0.
    {
        let mut term = Terminal::new(20, 6);
        term.set_scrollback_max_bytes(1_000);
        let mut stream = Stream::new();
        for i in 0..40usize {
            let line = format!("row-{i:02}\r\n");
            stream.process(line.as_bytes(), &mut term);
        }
        assert!(term.primary.scrollback_len() > 0);
        stream.process(b"\x1b[?7l", &mut term);
        term.resize(200, 10);
        assert_eq!(term.primary.max_scrollback, 0);
        assert_eq!(term.primary.scrollback_len(), 0);
        term.primary.assert_invariants();

        let snap = encode_snapshot(&term, &stream);
        let (decoded, _) = decode_snapshot(&snap, 4096).expect("zero-cap snapshot must decode");
        assert_eq!(snapshot_g3d(&decoded, 200, 10), snapshot_g3d(&term, 200, 10));
    }
}
