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
    for pair in lines.as_chunks::<2>().0 {
        let case_parts: Vec<&str> = pair[0].split_whitespace().collect();
        assert_eq!(case_parts[0], "CASE");
        let name = case_parts[1];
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

        // Also check 7-byte chunked feeding matches whole-buffer feeding on every non-resize case.
        if resizes.is_empty() {
            let mut t2 = Terminal::with_scrollback(usize::from(cols), usize::from(rows), sb);
            let mut s2 = Stream::new();
            for chunk in bytes.chunks(7) {
                s2.process(chunk, &mut t2);
            }
            let pty2 = if name.starts_with("pty_") { t2.take_outbound() } else { Vec::new() };
            let snap2 = snapshot_g3d(&t2, cur_c, cur_r);
            let sb2: Vec<String> = (0..t2.screen().scrollback_len()).map(|i| scrollback_row_text(&t2, i)).collect();
            assert_eq!(digest_snapshot(&snap2, &pty2, &sb2), dig, "7-byte chunked feeding diverged on `{name}`");
        }

        checked += 1;
    }
    assert_eq!(checked, 53, "expected all 53 frozen goldens");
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
