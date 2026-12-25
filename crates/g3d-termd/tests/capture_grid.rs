//! `capture`'s `"grid"` format (protocol 1.7) against a private daemon: a program prints a known
//! screen, and the grid capture is that screen's cells as data, run by run.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Starts `id`, a `cols`×`rows` terminal whose program writes `screen` as it is and then sleeps.
fn show(c: &mut Client, id: &str, cols: u16, rows: u16, screen: &str) {
    create(c, id, &["sh", "-c", r#"stty -opost; printf '%s' "$1"; exec sleep 100"#, "sh", screen], cols, rows);
}

fn grid(c: &mut Client, id: &str, history_rows: u32, unwrap: bool) -> CaptureGridReply {
    c.request(Op::Capture(Capture {
        id: id.into(),
        format: Some(CaptureFormat::Grid),
        history_rows: Some(history_rows),
        unwrap: Some(unwrap),
    }))
    .unwrap()
}

/// The grid capture once the program has drawn its screen: when some row's text ends in `last`.
fn grid_when(c: &mut Client, id: &str, history_rows: u32, unwrap: bool, last: &str) -> CaptureGridReply {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let g = grid(c, id, history_rows, unwrap);
        if g.grid.iter().any(|r| r.runs.iter().map(|r| r.text.as_str()).collect::<String>().ends_with(last)) {
            return g;
        }
        assert!(Instant::now() < until, "the program never drew {last:?}: {g:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The rows of a grid as wire JSON, for comparing with what PROTOCOL.md says they look like.
fn rows(g: &CaptureGridReply) -> Vec<Value> {
    g.grid.iter().map(|r| serde_json::to_value(r).unwrap()).collect()
}

#[test]
fn a_daemon_announces_capture_grid() {
    let d = Daemon::start();
    let c = d.client();
    assert!(c.welcome.features.iter().any(|f| f == "capture_grid"), "{:?}", c.welcome.features);
}

/// Colours (palette and RGB, never resolved), attributes and underline kinds, a wide character
/// and a grapheme cluster, bg-only cells from an erase, blank cells inside a line (what `vt`
/// sends as `ESC[nC`), and the trailing-blank trim: each comes back as the runs PROTOCOL.md says.
#[test]
fn a_grid_capture_is_the_cells_as_style_runs() {
    let d = Daemon::start();
    let mut c = d.client();
    let screen = [
        // 0: default, then a palette colour.
        "plain \x1b[32mgreen\x1b[0m",
        // 1: RGB fg on a 256-colour bg, bold italic; a curly underline in a palette colour; the
        // other flags.
        "\x1b[1;3;38;2;128;160;255;48;5;236mrgb\x1b[0m\x1b[4:3;58;5;9mu\x1b[0m\x1b[2;5;7;8;9;53mx\x1b[0m\x1b[4:2mw\x1b[0m",
        // 2: two wide characters, a narrow one, and e + U+0301 (one cell, two code points).
        "漢字ae\u{301}",
        // 3: an erase in a bg colour: bg-only cells to the end of the row.
        "ab\x1b[44m\x1b[K\x1b[0m",
        // 4: bg-only cells inside a line (ECH), then the cursor past them.
        "a\x1b[45m\x1b[3X\x1b[0m\x1b[3Cb",
        // 5: blank cells inside a line: the cursor moved, nothing printed there.
        "left\x1b[10Gright",
        // 6: trailing spaces in the default style: trimmed.
        "hi   ",
        // 7: trailing spaces in bold: kept (only blank default cells are trimmed).
        "\x1b[1mhi  \x1b[0m",
        // 8: empty.
        "",
        // 9: the cursor ends on the D.
        "END\x1b[10;3H",
    ]
    .join("\r\n");
    show(&mut c, "t", 20, 10, &screen);
    let g = grid_when(&mut c, "t", 0, false, "END");
    assert_eq!((g.rows, g.cols), (10, 20));
    let want = [
        json!({"runs": [{"text": "plain "}, {"text": "green", "fg": 2}]}),
        json!({"runs": [
            {"text": "rgb", "fg": "#80a0ff", "bg": 236, "attrs": ["bold", "italic"]},
            {"text": "u", "underline_color": 9, "attrs": ["underline_curly"]},
            {"text": "x", "attrs": ["faint", "blink", "inverse", "invisible", "strikethrough", "overline"]},
            {"text": "w", "attrs": ["underline_double"]},
        ]}),
        json!({"runs": [{"text": "漢字ae\u{301}"}]}),
        json!({"runs": [{"text": "ab"}, {"text": " ".repeat(18), "bg": 4}]}),
        json!({"runs": [{"text": "a"}, {"text": "   ", "bg": 5}, {"text": "b"}]}),
        json!({"runs": [{"text": "left     right"}]}),
        json!({"runs": [{"text": "hi"}]}),
        json!({"runs": [{"text": "hi  ", "attrs": ["bold"]}]}),
        json!({"runs": []}),
        json!({"runs": [{"text": "END"}]}),
    ];
    assert_eq!(rows(&g), want);
    assert_eq!(g.cursor, Some(GridCursor { row: 9, col: 2, visible: true }));
    // The reply has no `text`: a grid is data, not a replay program.
    let raw = c
        .request_raw(Op::Capture(Capture {
            id: "t".into(),
            format: Some(CaptureFormat::Grid),
            history_rows: None,
            unwrap: None,
        }))
        .unwrap();
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert!(v.get("text").is_none() && v["grid"].is_array(), "{v}");
}

/// Soft-wrapped rows say so (`wrapped`) and `unwrap` joins them into one line; `history_rows`
/// reaches into the scrollback, and the cursor's row follows what was joined.
#[test]
fn a_grid_capture_has_history_and_wrapped_rows_joined_with_unwrap() {
    let d = Daemon::start();
    let mut c = d.client();
    // Nine rows on a 4-row screen: L0–L4 go to the scrollback. The wrapped line is two rows.
    let screen = "L0\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5\r\nabcdefghijKLMNO\r\ntail\x1b[?25l";
    show(&mut c, "w", 10, 4, screen);
    let g = grid_when(&mut c, "w", 2, false, "tail");
    assert_eq!((g.rows, g.cols), (6, 10));
    assert_eq!(
        rows(&g),
        [
            json!({"runs": [{"text": "L3"}]}),
            json!({"runs": [{"text": "L4"}]}),
            json!({"runs": [{"text": "L5"}]}),
            json!({"wrapped": true, "runs": [{"text": "abcdefghij"}]}),
            json!({"runs": [{"text": "KLMNO"}]}),
            json!({"runs": [{"text": "tail"}]}),
        ]
    );
    assert_eq!(g.cursor, Some(GridCursor { row: 5, col: 4, visible: false }));

    let g = grid(&mut c, "w", 2, true);
    assert_eq!(g.rows, 6, "the rows read, as plain's count");
    assert_eq!(
        rows(&g),
        [
            json!({"runs": [{"text": "L3"}]}),
            json!({"runs": [{"text": "L4"}]}),
            json!({"runs": [{"text": "L5"}]}),
            json!({"runs": [{"text": "abcdefghijKLMNO"}]}),
            json!({"runs": [{"text": "tail"}]}),
        ]
    );
    assert_eq!(g.cursor, Some(GridCursor { row: 4, col: 4, visible: false }));

    // More history than there is: all of it.
    let g = grid(&mut c, "w", 100, false);
    assert_eq!((g.rows, g.grid.len()), (9, 9));
    assert_eq!(rows(&g)[0], json!({"runs": [{"text": "L0"}]}));
    assert_eq!(g.cursor.map(|c| c.row), Some(8));

    // The cursor inside a joined line counts cells from the line's start.
    let mut w = d.client();
    show(&mut w, "u", 10, 4, "0123456789abc\x1b[2;2H");
    let until = Instant::now() + Duration::from_secs(10);
    let g = loop {
        let g = grid(&mut c, "u", 0, true);
        if g.cursor.is_some_and(|c| c.col == 11) {
            break g;
        }
        assert!(Instant::now() < until, "{g:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(rows(&g)[0], json!({"runs": [{"text": "0123456789abc"}]}));
    assert_eq!(g.cursor, Some(GridCursor { row: 0, col: 11, visible: true }));
}

/// Control characters (`0x7f` DEL, C1 `U+0085`) never reach grid capture `text`: `g3d-vt` (`S4`)
/// strips C0/DEL/C1 controls at the cell boundary (storing blank cells rather than raw controls),
/// and `capture_grid` replaces any residual control with `U+FFFD`.
#[test]
fn a_grid_capture_has_no_control_characters() {
    let d = Daemon::start();
    let mut c = d.client();
    show(&mut c, "del", 20, 3, "a\x7fb\u{85}c END");
    let g = grid_when(&mut c, "del", 0, false, "END");
    let text: String = g.grid[0].runs.iter().map(|r| r.text.as_str()).collect();
    assert!(!text.chars().any(char::is_control), "{text:?}");
    assert!(text.starts_with("a b") || text.starts_with("a\u{fffd}b"), "{text:?}");
}

/// A wide character that doesn't fit at the end of a row goes to the next and leaves a blank
/// cell (a spacer head) behind: that cell is a space, so the wrapped row has all its cells and
/// the cursor's column, counted in cells, matches the text with and without `unwrap`.
#[test]
fn a_wide_character_at_the_wrap_column_leaves_a_space() {
    let d = Daemon::start();
    let mut c = d.client();
    show(&mut c, "wide", 10, 3, "123456789漢x");
    let g = grid_when(&mut c, "wide", 0, false, "漢x");
    assert_eq!(
        rows(&g)[..2],
        [json!({"wrapped": true, "runs": [{"text": "123456789 "}]}), json!({"runs": [{"text": "漢x"}]})]
    );
    assert_eq!(g.cursor, Some(GridCursor { row: 1, col: 3, visible: true }));

    let g = grid(&mut c, "wide", 0, true);
    assert_eq!(rows(&g)[0], json!({"runs": [{"text": "123456789 漢x"}]}));
    // 9 + the space + 漢's two cells + x: the cursor is after x, at cell 13 of the line.
    assert_eq!(g.cursor, Some(GridCursor { row: 0, col: 13, visible: true }));
}

/// On the alternate screen the grid is that screen, which has no scrollback, whatever
/// `history_rows` asks; a cursor in a row's trimmed blanks is past its runs.
#[test]
fn a_grid_capture_of_the_alternate_screen() {
    let d = Daemon::start();
    let mut c = d.client();
    let screen = "m0\r\nm1\r\nm2\r\nm3\r\nm4\r\nm5\x1b[?1049h\x1b[Halt\x1b[3;1HEND\x1b[2;7H";
    show(&mut c, "alt", 10, 4, screen);
    let g = grid_when(&mut c, "alt", 100, false, "END");
    assert_eq!((g.rows, g.grid.len()), (4, 4));
    assert_eq!(
        rows(&g),
        [
            json!({"runs": [{"text": "alt"}]}),
            json!({"runs": []}),
            json!({"runs": [{"text": "END"}]}),
            json!({"runs": []}),
        ]
    );
    assert_eq!(g.cursor, Some(GridCursor { row: 1, col: 6, visible: true }));
}
