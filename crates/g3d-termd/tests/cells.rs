//! Integration tests for protocol 1.11 `CELLS` (`0x86`, feature `cells`) and extended `Modes`.
//! Every test is event-driven and sleep-free.

mod common;

use common::{Daemon, create, stalled_client};
use g3d::Client;
use g3d_wire::cells::{
    CELLS_CLUSTER_BASE, CellsFrame, ColorSpec, ScrollShift, WireCursorShape, cell_attrs, cells_flags, decode_cells,
};
use g3d_wire::frame::{Frame, ty};
use g3d_wire::msg::*;
use std::io::Write;
use std::time::{Duration, Instant};

fn sub_cells(id: &str, role: Role, flow: Option<Flow>, suspended: Option<bool>) -> Subscribe {
    Subscribe {
        id: id.into(),
        mode: Mode::Cells,
        role,
        history_rows: Some(10), // ignored in mode: "cells"
        flow,
        cols: None,
        rows: None,
        if_vacant: None,
        transient: None,
        lease: None,
        viewport: None,
        state_events: Some(true),
        suspended,
        last_created_at: None,
    }
}

fn sub_raw(id: &str, role: Role) -> Subscribe {
    Subscribe {
        id: id.into(),
        mode: Mode::Raw,
        role,
        history_rows: None,
        flow: None,
        cols: None,
        rows: None,
        if_vacant: None,
        transient: None,
        lease: None,
        viewport: None,
        state_events: Some(true),
        suspended: None,
        last_created_at: None,
    }
}

/// Minimal test screen model that applies `CELLS` frames (FULL, HAS_SCROLL, dirty rows, clusters,
/// colors, hyperlinks) to verify end-to-end stream integrity and consecutive `frame_id`s.
struct MiniScreen {
    cols: u16,
    rows: u16,
    grid: Vec<Vec<String>>,
    wrapped: Vec<bool>,
    last_frame_id: Option<u64>,
    last_header: Option<g3d_wire::CellsHeader>,
    colors: g3d_wire::ColorOverrides,
    last_styles: Vec<g3d_wire::WireStyle>,
    links: Vec<(u16, u16, u16, String)>,
}

impl MiniScreen {
    fn new() -> Self {
        Self {
            cols: 0,
            rows: 0,
            grid: Vec::new(),
            wrapped: Vec::new(),
            last_frame_id: None,
            last_header: None,
            colors: Default::default(),
            last_styles: Vec::new(),
            links: Vec::new(),
        }
    }

    fn apply(&mut self, f: &CellsFrame) {
        if f.header.is_full() {
            assert_eq!(f.header.frame_id, 1, "FULL frame must have frame_id = 1");
            self.cols = f.header.cols;
            self.rows = f.header.rows;
            self.grid = vec![vec![String::new(); usize::from(self.cols)]; usize::from(self.rows)];
            self.wrapped = vec![false; usize::from(self.rows)];
            self.links.clear();
            self.colors = f.colors.clone().unwrap_or_default();
        } else {
            let prev = self.last_frame_id.expect("delta before FULL");
            assert_eq!(f.header.frame_id, prev + 1, "delta frame_id must increment by 1");
            assert_eq!((f.header.cols, f.header.rows), (self.cols, self.rows));
            if let Some(c) = &f.colors {
                self.colors = c.clone();
            }
            if let Some(sc) = f.scroll {
                self.apply_scroll(sc);
            }
        }
        for row in &f.rows {
            let y = usize::from(row.row_y);
            self.grid[y] = vec![String::new(); usize::from(self.cols)];
            self.wrapped[y] = row.is_soft_wrapped();
            self.links.retain(|(r, _, _, _)| *r != row.row_y);
            for (x, cell) in row.cells.iter().enumerate() {
                let s = if cell.content == 0 {
                    String::new()
                } else if cell.content >= CELLS_CLUSTER_BASE {
                    f.clusters[(cell.content - CELLS_CLUSTER_BASE) as usize].clone()
                } else {
                    char::from_u32(cell.content).unwrap().to_string()
                };
                self.grid[y][x] = s;
            }
        }
        if let Some(hl) = &f.hyperlinks {
            for sp in &hl.spans {
                self.links.push((sp.row, sp.start_col, sp.end_col, hl.uris[usize::from(sp.uri_idx)].clone()));
            }
        }
        self.last_frame_id = Some(f.header.frame_id);
        self.last_header = Some(f.header);
        self.last_styles = f.styles.clone();
    }

    fn apply_scroll(&mut self, sc: ScrollShift) {
        let top = usize::from(sc.top);
        let bottom = usize::from(sc.bottom);
        let k = usize::from(sc.delta.unsigned_abs());
        if sc.delta < 0 {
            for y in top..bottom - k {
                self.grid.swap(y, y + k);
                self.wrapped.swap(y, y + k);
            }
            for y in bottom - k..bottom {
                self.grid[y] = vec![String::new(); usize::from(self.cols)];
                self.wrapped[y] = false;
            }
        } else {
            for y in (top + k..bottom).rev() {
                self.grid.swap(y, y - k);
                self.wrapped.swap(y, y - k);
            }
            for y in top..top + k {
                self.grid[y] = vec![String::new(); usize::from(self.cols)];
                self.wrapped[y] = false;
            }
        }
        self.links.retain_mut(|(r, _, _, _)| {
            if *r >= sc.top && *r < sc.bottom {
                let nr = i32::from(*r) + i32::from(sc.delta);
                if nr >= i32::from(sc.top) && nr < i32::from(sc.bottom) {
                    *r = nr as u16;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
    }

    fn row_text(&self, y: usize) -> String {
        self.grid.get(y).map(|r| r.concat().trim_end().to_owned()).unwrap_or_default()
    }

    fn all_text(&self) -> String {
        (0..self.grid.len()).map(|y| self.row_text(y)).collect::<Vec<_>>().join("\n")
    }
}

struct FrameQueue {
    buf: std::collections::VecDeque<Frame>,
}

impl FrameQueue {
    fn new() -> Self {
        Self { buf: std::collections::VecDeque::new() }
    }

    fn next_for(&mut self, c: &mut Client, handle: u32) -> Frame {
        for f in c.take_backlog() {
            self.buf.push_back(f);
        }
        loop {
            if let Some(pos) = self.buf.iter().position(|f| f.stream == handle) {
                return self.buf.remove(pos).unwrap();
            }
            let f = c.next_frame().unwrap();
            if f.stream == handle {
                return f;
            }
            self.buf.push_back(f);
        }
    }
}

fn wait_cells_until(
    c: &mut Client,
    q: &mut FrameQueue,
    handle: u32,
    screen: &mut MiniScreen,
    mut pred: impl FnMut(&MiniScreen, &[CellsFrame], &[Event]) -> bool,
) -> (Vec<CellsFrame>, Vec<Event>) {
    let until = Instant::now() + Duration::from_secs(15);
    let mut frames = Vec::new();
    let mut events = Vec::new();
    loop {
        if pred(screen, &frames, &events) {
            return (frames, events);
        }
        assert!(Instant::now() < until, "timed out waiting for CELLS state; screen:\n{}", screen.all_text());
        let f = q.next_for(c, handle);
        match f.ty {
            ty::CELLS => {
                let cf = decode_cells(&f.payload).expect("valid CELLS frame");
                screen.apply(&cf);
                frames.push(cf);
            }
            ty::EVENT => {
                let ev: Event = serde_json::from_slice(&f.payload).expect("valid EVENT");
                events.push(ev);
            }
            other => panic!("unexpected frame ty {other:#x} on mode:cells handle"),
        }
    }
}

#[test]
fn cells_subscribe_ordering_deltas_scroll_and_mixed_raw_coexistence() {
    let d = Daemon::start();
    let mut c1 = Client::connect(&d.socket, "cells-1").unwrap();
    let mut c2 = Client::connect(&d.socket, "cells-2").unwrap();
    let mut raw = Client::connect(&d.socket, "raw-1").unwrap();
    for cli in [&mut c1, &mut c2, &mut raw] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    assert_eq!(c1.welcome.proto, PROTO);
    assert!(c1.welcome.features.iter().any(|f| f == "cells"));
    assert!(c1.welcome.features.iter().any(|f| f == "clipboard"));

    let gate = d.dir.join("cells-gate1.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         printf 'R0\\r\\nR1\\r\\nR2\\r\\nR3\\r\\nR4\\r\\nR5'; \
         read -r _ < '{g}'; \
         printf '_EDITED\\r\\nR6'; \
         read -r _ < '{g}'; \
         printf '\\r\\nR7'; \
         read -r _ < '{g}'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut c1, "t1", &["sh", "-c", &script], 30, 6);
    let h = cr.handle;

    // Subscribe c1 (cells) and raw (raw) on the same terminal.
    let _: SubscribeReply = c1.request(Op::Subscribe(sub_cells("t1", Role::Own, None, None))).unwrap();
    let _: SubscribeReply = raw.request(Op::Subscribe(sub_raw("t1", Role::Watch))).unwrap();

    let mut q1 = FrameQueue::new();
    let mut q2 = FrameQueue::new();
    let mut qraw = FrameQueue::new();

    // Verify EVENT state strictly precedes initial CELLS (FULL, frame_id=1).
    let f0 = q1.next_for(&mut c1, h);
    assert_eq!(f0.ty, ty::EVENT, "EVENT state must strictly precede initial CELLS");
    let ev0: Event = serde_json::from_slice(&f0.payload).unwrap();
    assert!(matches!(ev0, Event::State(_)));

    let mut s1 = MiniScreen::new();
    let (init_frames, _) =
        wait_cells_until(&mut c1, &mut q1, h, &mut s1, |s, fs, _| !fs.is_empty() && s.row_text(5) == "R5");
    assert!(init_frames[0].header.is_full());
    assert_eq!(init_frames[0].header.frame_id, 1);

    // Stage 1: mutate bottom row in place ("_EDITED") then scroll up 1 ("\r\nR6").
    writeln!(gate_fd, "go1").unwrap();
    gate_fd.flush().unwrap();
    let (st1_frames, _) = wait_cells_until(&mut c1, &mut q1, h, &mut s1, |s, _, _| s.row_text(5) == "R6");
    assert_eq!(s1.row_text(0), "R1");
    assert_eq!(s1.row_text(4), "R5_EDITED", "in-place edit before scroll must not be lost");
    assert_eq!(s1.row_text(5), "R6");
    assert!(
        st1_frames.iter().any(|f| f.scroll == Some(ScrollShift { top: 0, bottom: 6, delta: -1 })),
        "primary-screen scroll should emit HAS_SCROLL delta: {st1_frames:?}"
    );

    // Mid-session second cells subscriber gets FULL (frame_id=1) without disturbing c1's frame_id.
    let c1_id_before = s1.last_frame_id.unwrap();
    let _: SubscribeReply = c2.request(Op::Subscribe(sub_cells("t1", Role::Watch, None, None))).unwrap();
    let mut s2 = MiniScreen::new();
    let (s2_init, _) =
        wait_cells_until(&mut c2, &mut q2, h, &mut s2, |s, fs, _| !fs.is_empty() && s.row_text(5) == "R6");
    assert!(s2_init[0].header.is_full());
    assert_eq!(s2_init[0].header.frame_id, 1);
    assert_eq!(s2.row_text(4), "R5_EDITED");

    // Stage 2: another scroll reaches BOTH cells subs with independent consecutive frame_ids.
    writeln!(gate_fd, "go2").unwrap();
    gate_fd.flush().unwrap();
    let _ = wait_cells_until(&mut c1, &mut q1, h, &mut s1, |s, _, _| s.row_text(5) == "R7");
    let _ = wait_cells_until(&mut c2, &mut q2, h, &mut s2, |s, _, _| s.row_text(5) == "R7");
    assert!(s1.last_frame_id.unwrap() > c1_id_before);
    assert!(s2.last_frame_id.unwrap() >= 2);
    assert_eq!(s1.all_text(), s2.all_text());

    // Raw subscriber still gets raw frames cleanly (EVENT state + REPAINT/OUTPUT, never CELLS).
    let mut saw_raw_r7 = false;
    let until = Instant::now() + Duration::from_secs(10);
    let mut raw_buf = Vec::new();
    while !saw_raw_r7 {
        assert!(Instant::now() < until, "raw sub missed R7");
        let rf = qraw.next_for(&mut raw, h);
        assert_ne!(rf.ty, ty::CELLS, "raw sub must never receive CELLS");
        if rf.ty == ty::REPAINT || rf.ty == ty::OUTPUT {
            raw_buf.extend_from_slice(&rf.payload);
            if raw_buf.windows(2).any(|w| w == b"R7") {
                saw_raw_r7 = true;
            }
        }
    }
}

#[test]
fn cells_styles_wide_graphemes_colors_reverse_video_hyperlinks_sync_and_modes() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "cells-rich").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let gate = d.dir.join("cells-rich.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Stage 0: styles, wide CJK with colored bg, ZWJ emoji cluster, OSC 8 hyperlink (incl. space),
    // OSC 4/10/12 overrides, DECSCNM (?5h), DECSET 2026 (?2026h), mouse button (?1002h) + sgr (?1006h),
    // kitty keyboard (> 5 u), bar cursor (DECSCUSR 6).
    // Stage 1: reset OSC 110, turn off ?5l and ?2026l, overwrite hyperlink row to clear link.
    let script = format!(
        "stty raw -echo; \
         printf '\\033[1;2;3;4:3;58:5:9;38;2;10;20;30;48;5;4mA\\033[0m'; \
         printf '\\033[41m你好\\033[0m'; \
         printf '👨‍👩‍👧‍👦\\r\\n'; \
         printf '\\033]8;;https://example.org/x\\033\\\\link \\033]8;;\\033\\\\DONE1\\r\\n'; \
         printf '\\033]4;1;rgb:ff/11/22\\007\\033]10;#aabbcc\\007\\033]12;#010203\\007'; \
         printf '\\033[?5h\\033[?2026h\\033[?1002h\\033[?1006h\\033[>5u\\033[6 q'; \
         read -r _ < '{g}'; \
         printf '\\033]110\\007\\033[?5l\\033[?2026l\\033[2;1H\\033[2KCLEAN2'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut c, "rich", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("rich", Role::Own, None, None))).unwrap();

    let mut s = MiniScreen::new();
    let mut q = FrameQueue::new();
    let mut last_modes: Option<Modes> = None;
    let (frames1, evs1) = wait_cells_until(&mut c, &mut q, h, &mut s, |s, _, evs| {
        for e in evs {
            if let Event::State(st) = e {
                last_modes = Some(st.modes);
            }
        }
        s.row_text(1).contains("DONE1")
            && s.last_header.is_some_and(|hdr| {
                hdr.is_sync_active() && hdr.is_reverse_video() && hdr.cursor_shape() == Some(WireCursorShape::Bar)
            })
            && last_modes.is_some_and(|m| m.kitty_keyboard == Some(5))
    });
    for e in &evs1 {
        if let Event::State(st) = e {
            last_modes = Some(st.modes);
        }
    }
    let m = last_modes.expect("state event modes");
    assert!(m.mouse && m.mouse_sgr);
    assert_eq!(m.mouse_tracking, Some(MouseTracking::Button));
    assert_eq!(m.mouse_format, Some(MouseFormat::Sgr));
    assert_eq!(m.kitty_keyboard, Some(5));

    // Check colors overrides.
    assert_eq!(s.colors.fg, ColorSpec::Rgb(0xaa, 0xbb, 0xcc));
    assert_eq!(s.colors.cursor, ColorSpec::Rgb(0x01, 0x02, 0x03));
    assert!(s.colors.palette.iter().any(|p| p.idx == 1 && (p.r, p.g, p.b) == (0xff, 0x11, 0x22)));

    // Check row 0 rich cells from the frame that painted row 0.
    let r0_frame = frames1.iter().rev().find(|f| f.rows.iter().any(|r| r.row_y == 0)).expect("row 0");
    let r0 = r0_frame.rows.iter().find(|r| r.row_y == 0).unwrap();
    // Col 0: 'A' with bold|dim|italic|curly-underline|underline_color, fg rgb(10,20,30), bg pal(4), ul pal(9)
    let st_a = r0_frame.styles[usize::from(r0.cells[0].style_idx)];
    assert_eq!(r0.cells[0].content, 'A' as u32);
    assert_eq!(st_a.fg, ColorSpec::Rgb(10, 20, 30));
    assert_eq!(st_a.bg, ColorSpec::Palette(4));
    assert_eq!(st_a.ul, ColorSpec::Palette(9));
    assert_ne!(st_a.attrs & cell_attrs::BOLD, 0);
    assert_ne!(st_a.attrs & cell_attrs::DIM, 0);
    assert_ne!(st_a.attrs & cell_attrs::ITALIC, 0);
    assert_ne!(st_a.attrs & cell_attrs::UNDERLINE_COLOR, 0);
    assert_eq!((st_a.attrs & cell_attrs::UNDERLINE_MASK) >> cell_attrs::UNDERLINE_SHIFT, cell_attrs::UNDERLINE_CURLY);
    // Col 1..3: wide '你' + SpacerTail inheriting style_idx (bg Palette(1)).
    assert_eq!(r0.cells[1].width, 2);
    assert_eq!(r0.cells[2].width, 0);
    assert_eq!(r0.cells[2].style_idx, r0.cells[1].style_idx, "SpacerTail must inherit WideHead style");
    assert_eq!(r0_frame.styles[usize::from(r0.cells[1].style_idx)].bg, ColorSpec::Palette(1));
    // ZWJ cluster present on row 0.
    assert!(s.row_text(0).contains("👨‍👩‍👧‍👦"));

    // Check OSC 8 hyperlink span includes the trailing linked space ("link " = cols 0..5).
    assert_eq!(s.links, vec![(1, 0, 5, "https://example.org/x".to_owned())]);

    // Stage 1: reset fg override, clear REVERSE_VIDEO + SYNC_ACTIVE, overwrite row 1 -> clears hyperlink!
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    let _ = wait_cells_until(&mut c, &mut q, h, &mut s, |s, _, _| {
        s.row_text(1) == "CLEAN2"
            && s.colors.fg == ColorSpec::Default
            && s.last_header.is_some_and(|hdr| !hdr.is_sync_active() && !hdr.is_reverse_video())
    });
    assert!(s.links.is_empty(), "overwriting linked row must clear its hyperlink spans");
}

#[test]
fn cells_resize_repaint_view_input_snap_and_suspend() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "cells-ops").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let gate = d.dir.join("cells-ops.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         i=1; while [ $i -le 20 ]; do printf 'LINE_%02d\\r\\n' $i; i=$((i+1)); done; \
         printf 'LIVE_END'; \
         read -r _ < '{g}'; \
         printf '\\r\\nAFTER_SUSPEND'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut c, "ops", &["sh", "-c", &script], 30, 5);
    let h = cr.handle;
    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("ops", Role::Own, None, None))).unwrap();

    let mut s = MiniScreen::new();
    let mut q = FrameQueue::new();
    let _ = wait_cells_until(&mut c, &mut q, h, &mut s, |s, _, _| s.all_text().contains("LIVE_END"));

    // 1. Explicit Op::Repaint -> fresh FULL (frame_id=1).
    let _: Empty = c.request(Op::Repaint(RepaintOp { handle: h, history_rows: None })).unwrap();
    let (rep_frames, _) = wait_cells_until(&mut c, &mut q, h, &mut s, |_, fs, _| fs.iter().any(|f| f.header.is_full()));
    assert_eq!(rep_frames.last().unwrap().header.frame_id, 1);

    // 2. Op::View into scrollback -> FULL | VIEW with hidden cursor and LINE_01 visible.
    let vr: ViewReply = c.request(Op::View(View { handle: h, delta: Some(100), live: None })).unwrap();
    assert!(vr.offset > 0);
    let (view_frames, _) =
        wait_cells_until(&mut c, &mut q, h, &mut s, |_, fs, _| fs.iter().any(|f| f.header.is_view()));
    let vf = view_frames.last().unwrap();
    assert!(vf.header.is_full() && vf.header.is_view());
    assert!(!vf.header.cursor_visible());
    assert!(s.row_text(0).contains("LINE_01"));

    // 3. Typing INPUT while in VIEW snaps back to live with a FULL (non-VIEW) CELLS frame!
    c.input(h, b"").unwrap(); // zero-byte input still snaps view to live
    let (snap_frames, _) = wait_cells_until(&mut c, &mut q, h, &mut s, |_, fs, _| {
        fs.iter().any(|f| f.header.is_full() && !f.header.is_view())
    });
    assert!(snap_frames.last().unwrap().header.is_full());
    assert!(s.all_text().contains("LIVE_END"));

    // 4. Resize -> EVENT state strictly ahead of CELLS (FULL) at new dimensions.
    let _: Empty = c.request(Op::Resize(Resize { handle: h, cols: 40, rows: 8 })).unwrap();
    let mut saw_new_state_before_cells = false;
    let mut saw_new_cells = false;
    let until = Instant::now() + Duration::from_secs(10);
    while !saw_new_cells {
        assert!(Instant::now() < until, "timed out waiting for resize CELLS FULL");
        let f = q.next_for(&mut c, h);
        match f.ty {
            ty::EVENT => {
                if let Event::State(st) = serde_json::from_slice(&f.payload).unwrap()
                    && (st.cols, st.rows) == (40, 8)
                {
                    assert!(!saw_new_cells, "EVENT state must precede resized CELLS");
                    saw_new_state_before_cells = true;
                }
            }
            ty::CELLS => {
                let cf = decode_cells(&f.payload).unwrap();
                s.apply(&cf);
                if (cf.header.cols, cf.header.rows) == (40, 8) {
                    assert!(cf.header.is_full());
                    assert!(saw_new_state_before_cells, "resized CELLS arrived before EVENT state");
                    saw_new_cells = true;
                }
            }
            other => panic!("unexpected frame {other:#x}"),
        }
    }

    // 5. Suspend: zero CELLS frames while suspended, then EVENT state + CELLS (FULL) on unsuspend.
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(h), all: None, suspended: true })).unwrap();
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    // Wait until daemon processed AFTER_SUSPEND using capture (plain), then sync barrier on c.
    let until = Instant::now() + Duration::from_secs(10);
    while !c
        .request::<CaptureReply>(Op::Capture(Capture {
            id: "ops".into(),
            format: None,
            history_rows: None,
            unwrap: None,
        }))
        .unwrap()
        .text
        .contains("AFTER_SUSPEND")
    {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    let _: SyncReply = c.request(Op::Sync(HandleOnly { handle: h })).unwrap();
    for f in c.take_backlog() {
        assert_ne!(f.ty, ty::CELLS, "suspended handle must receive zero CELLS frames");
    }

    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(h), all: None, suspended: false })).unwrap();
    let mut saw_unsuspend_state = false;
    let mut saw_unsuspend_full = false;
    let until = Instant::now() + Duration::from_secs(10);
    while !saw_unsuspend_full {
        assert!(Instant::now() < until);
        let f = q.next_for(&mut c, h);
        match f.ty {
            ty::EVENT => {
                if let Event::State(st) = serde_json::from_slice(&f.payload).unwrap()
                    && !st.you.suspended
                {
                    saw_unsuspend_state = true;
                }
            }
            ty::CELLS => {
                let cf = decode_cells(&f.payload).unwrap();
                s.apply(&cf);
                assert!(saw_unsuspend_state, "EVENT state must precede unsuspend CELLS FULL");
                assert!(cf.header.is_full());
                assert!(s.all_text().contains("AFTER_SUSPEND"));
                saw_unsuspend_full = true;
            }
            other => panic!("unexpected frame {other:#x}"),
        }
    }
}

#[test]
fn cells_lossy_lag_recovery_emits_lagged_state_and_full() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--lossy-queue",
        "2048",
        "--status-min-interval-ms",
        "10",
        "--status-interval-ms",
        "10",
    ]);
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    let mut sf = Client::connect(&d.socket, "status-follow").unwrap();
    let mut slow = stalled_client(&d);
    for cli in [&mut ctrl, &mut sf, &mut slow] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(10) })).unwrap();

    let gate = d.dir.join("cells-lag.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Flood enough distinct lines to fill the Unix socket buffer + 2048 B lossy queue even after
    // burst coalescing, guaranteeing `slow` trips real lossy lag before `FLOOD_DONE`.
    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; read -r _ < '{}'; \
         i=1; while [ $i -le 30000 ]; do \
           printf 'F%06d_0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\\r\\n' $i; \
           i=$((i+1)); \
         done; \
         printf '\\033]2;after-lag\\007FLOOD_DONE'; \
         exec sleep 100",
        gate.display(),
    );
    let cr = create(&mut ctrl, "lag", &["sh", "-c", &script], 80, 24);
    let h = cr.handle;

    let _: SubscribeReply =
        slow.request(Op::Subscribe(sub_cells("lag", Role::Watch, Some(Flow::Lossy), None))).unwrap();
    let mut s = MiniScreen::new();
    let mut q = FrameQueue::new();
    let until = Instant::now() + Duration::from_secs(10);
    while !s.all_text().contains("READY") {
        assert!(Instant::now() < until, "slow never saw READY");
        let f = q.next_for(&mut slow, h);
        if f.ty == ty::CELLS {
            s.apply(&decode_cells(&f.payload).unwrap());
        }
    }

    // Also subscribe `ctrl` (`Mode::None`) to observe the final title without lagging.
    let sctrl: SubscribeReply = ctrl
        .request(Op::Subscribe(Subscribe {
            id: "lag".into(),
            mode: Mode::None,
            role: Role::Watch,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: Some(true),
            suspended: None,
            last_created_at: None,
        }))
        .unwrap();

    // Start the flood while `slow` is NOT reading; wait event-driven via `status_follow` for
    // `slow` to enter real lossy lag, and via `ctrl` for the flood to finish.
    use std::io::Write;
    gate_fd.write_all(b"go\n").unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    let mut observed_lagging = false;
    while !observed_lagging {
        assert!(Instant::now() < until, "slow never entered lossy lag");
        let f = sf.read_frame().unwrap();
        if f.ty == ty::EVENT
            && f.stream == 0
            && let Ok(Event::Status(st)) = serde_json::from_slice::<Event>(&f.payload)
            && st.terminals.iter().any(|t| t.id == "lag" && t.subscribers.iter().any(|sub| sub.lagging))
        {
            observed_lagging = true;
        }
    }
    let mut ctrl_q = FrameQueue::new();
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "ctrl never saw after-lag title");
        let f = ctrl_q.next_for(&mut ctrl, sctrl.handle);
        if f.ty == ty::EVENT
            && let Ok(Event::State(st)) = serde_json::from_slice::<Event>(&f.payload)
            && st.title == "after-lag"
        {
            break;
        }
    }

    // Now drain `slow`: MUST observe EVENT lagged -> EVENT state -> CELLS (FULL) and converge to FLOOD_DONE.
    let mut saw_lagged = false;
    let mut state_after_lagged = false;
    let mut full_after_lagged = false;
    let until = Instant::now() + Duration::from_secs(15);
    while !s.all_text().contains("FLOOD_DONE") || !full_after_lagged {
        assert!(
            Instant::now() < until,
            "slow client never converged; saw_lagged={saw_lagged} full={full_after_lagged}"
        );
        let f = q.next_for(&mut slow, h);
        match f.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Lagged { dropped, .. } => {
                    assert!(dropped > 0);
                    saw_lagged = true;
                    state_after_lagged = false;
                    full_after_lagged = false;
                }
                Event::State(_) if saw_lagged && !full_after_lagged => {
                    state_after_lagged = true;
                }
                _ => {}
            },
            ty::CELLS => {
                let cf = decode_cells(&f.payload).unwrap();
                if saw_lagged && !full_after_lagged {
                    assert!(state_after_lagged, "EVENT state must precede resync CELLS (FULL)");
                    assert!(cf.header.is_full(), "first CELLS after EVENT lagged must be FULL");
                    assert_eq!(cf.header.flags & cells_flags::VIEW, 0);
                    full_after_lagged = true;
                }
                s.apply(&cf);
            }
            other => panic!("unexpected frame {other:#x}"),
        }
    }
    assert!(saw_lagged, "test must genuinely trip lossy lag on Mode::Cells");
    assert!(full_after_lagged, "lagged Mode::Cells sub must receive resync CELLS (FULL)");
    assert!(s.all_text().contains("FLOOD_DONE"));
}

#[test]
fn cells_oversized_full_drops_without_killing_connection_and_recovers_on_shrink() {
    let d = Daemon::start_with(&["--idle-exit", "0"]);
    let mut c = Client::connect(&d.socket, "oversized").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();

    // 2048x1050 = 2,150,400 cells (~17.2 MiB > 16 MiB DEFAULT_MAX_FRAME when filled).
    let cr = create(
        &mut c,
        "huge",
        &[
            "sh",
            "-c",
            "stty raw -echo; \
             line=$(printf '%02048d' 0 | tr '0' 'X'); \
             i=0; while [ $i -lt 1050 ]; do printf '%s' \"$line\"; i=$((i+1)); done; \
             printf '\\033]2;filled\\007'; \
             exec sleep 100",
        ],
        2048,
        1050,
    );
    let h = cr.handle;

    // Wait until the huge screen is filled while subscribing in Mode::None first.
    let _: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "huge".into(),
            mode: Mode::None,
            role: Role::Own,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: Some(true),
            suspended: None,
            last_created_at: None,
        }))
        .unwrap();
    let mut q = FrameQueue::new();
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "huge screen never finished filling");
        let f = q.next_for(&mut c, h);
        if f.ty == ty::EVENT
            && let Ok(Event::State(st)) = serde_json::from_slice::<Event>(&f.payload)
            && st.title == "filled"
        {
            break;
        }
    }

    // Now a second connection subscribes in Mode::Cells: the initial FULL is > 16 MiB, so the
    // daemon must drop it instead of sending a > max_frame frame that breaks framing.
    let mut viewer = Client::connect(&d.socket, "cells-viewer").unwrap();
    viewer.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: SubscribeReply =
        viewer.request(Op::Subscribe(sub_cells("huge", Role::Watch, Some(Flow::Lossy), None))).unwrap();

    // Connection MUST still be alive and answer normal requests cleanly!
    let list: ListReply = viewer.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "huge"));

    // Shrink back to 80x24: viewer must now receive a valid FULL CELLS frame and recover cleanly!
    let _: Empty = c.request(Op::Resize(Resize { handle: h, cols: 80, rows: 24 })).unwrap();
    let mut vq = FrameQueue::new();
    let mut vs = MiniScreen::new();
    let until = Instant::now() + Duration::from_secs(15);
    let mut recovered = false;
    while !recovered {
        assert!(Instant::now() < until, "viewer never received recovered FULL after shrink");
        let f = vq.next_for(&mut viewer, h);
        if f.ty == ty::CELLS {
            let cf = decode_cells(&f.payload).unwrap();
            assert!(cf.header.is_full(), "recovery after oversized drop must be FULL");
            assert_eq!((cf.header.cols, cf.header.rows), (80, 24));
            vs.apply(&cf);
            recovered = true;
        }
    }
    assert!(vs.all_text().contains("XXXX"));
}

fn b64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 0x3f) as usize] as char);
        out.push(T[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

/// (1.12, feature `clipboard`) Write-only OSC 52 delivery in `Mode::Cells`:
/// - `Mode::Cells` unsuspended subscriber receives valid writes (`c`, `p`, explicit clear `""`),
/// - `?` query is strictly blocked (zero `Event::Clipboard` and zero PTY reply bytes),
/// - invalid base64, invalid UTF-8, and payloads > `MAX_CLIPBOARD_BYTES` are safely dropped,
/// - `Mode::Raw` and suspended `Mode::Cells` subscribers receive zero `Event::Clipboard` frames.
#[test]
fn osc52_clipboard_cells_write_only_and_bounded() {
    let d = Daemon::start();
    let mut cells = Client::connect(&d.socket, "cells-clip").unwrap();
    let mut susp = Client::connect(&d.socket, "cells-susp").unwrap();
    let mut raw = Client::connect(&d.socket, "raw-clip").unwrap();
    for cli in [&mut cells, &mut susp, &mut raw] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    assert_eq!(cells.welcome.proto, PROTO);
    assert!(cells.welcome.features.iter().any(|f| f == "clipboard"));

    // Prepare the exact OSC 52 byte stream in a file inside the test's private dir so the
    // test is portable across Linux and macOS without external base64/python tools.
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("\x1b]52;c;{}\x07", b64_encode(b"hello clipboard")).as_bytes());
    payload.extend_from_slice(format!("\x1b]52;p;{}\x1b\\", b64_encode(b"primary text")).as_bytes());
    payload.extend_from_slice(b"\x1b]52;c;\x07"); // explicit clear -> ""
    payload.extend_from_slice(b"\x1b]52;c;?\x07"); // query -> strictly blocked
    payload.extend_from_slice(b"\x1b]52;c;***bad***\x07"); // invalid base64 -> dropped
    payload.extend_from_slice(b"\x1b]52;c;/w==\x07"); // invalid UTF-8 (0xff) -> dropped
    let oversized = vec![b'A'; MAX_CLIPBOARD_BYTES + 1];
    payload.extend_from_slice(format!("\x1b]52;c;{}\x07", b64_encode(&oversized)).as_bytes());
    payload.extend_from_slice(format!("\x1b]52;c;{}\x07", b64_encode(b"after-drop")).as_bytes());
    let payload_path = d.dir.join("osc52.bin");
    std::fs::write(&payload_path, &payload).unwrap();

    let gate = d.dir.join("clip-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         read -r _ < '{g}'; \
         cat '{p}'; \
         printf 'SENT\\r\\n'; \
         b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); \
         printf 'STDIN=[%s]\\r\\n' \"$b\"; \
         exec sleep 100",
        g = gate.display(),
        p = payload_path.display(),
    );
    let cr = create(&mut cells, "clip", &["sh", "-c", &script], 40, 8);
    let h = cr.handle;

    let _: SubscribeReply = cells.request(Op::Subscribe(sub_cells("clip", Role::Own, None, None))).unwrap();
    let _: SubscribeReply = susp.request(Op::Subscribe(sub_cells("clip", Role::Watch, None, Some(true)))).unwrap();
    let _: SubscribeReply = raw.request(Op::Subscribe(sub_raw("clip", Role::Watch))).unwrap();

    // Drain initial FULL on `cells` so it is synced before releasing the child.
    let mut cq = FrameQueue::new();
    let mut cs = MiniScreen::new();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < until, "cells never received initial FULL");
        let f = cq.next_for(&mut cells, h);
        if f.ty == ty::CELLS {
            let cf = decode_cells(&f.payload).unwrap();
            cs.apply(&cf);
            break;
        }
    }

    // Release child to emit the entire OSC 52 sequence stream.
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();

    let mut clip_events: Vec<(String, String)> = Vec::new();
    let until = Instant::now() + Duration::from_secs(15);
    while !cs.all_text().contains("SENT") {
        assert!(Instant::now() < until, "cells never saw SENT; text={:?}", cs.all_text());
        let f = cq.next_for(&mut cells, h);
        match f.ty {
            ty::CELLS => cs.apply(&decode_cells(&f.payload).unwrap()),
            ty::EVENT => {
                if let Ok(Event::Clipboard { selection, text }) = serde_json::from_slice::<Event>(&f.payload) {
                    clip_events.push((selection, text));
                }
            }
            _ => {}
        }
    }

    // Send a single sentinel byte 'Z' (0x5a). If the OSC 52 `?` query had produced any PTY reply,
    // the child's `dd bs=1 count=1` would read 0x1b instead of 0x5a.
    cells.input(h, b"Z").unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !cs.all_text().contains("STDIN=[") {
        assert!(Instant::now() < until, "cells never saw STDIN marker; text={:?}", cs.all_text());
        let f = cq.next_for(&mut cells, h);
        match f.ty {
            ty::CELLS => cs.apply(&decode_cells(&f.payload).unwrap()),
            ty::EVENT => {
                if let Ok(Event::Clipboard { selection, text }) = serde_json::from_slice::<Event>(&f.payload) {
                    clip_events.push((selection, text));
                }
            }
            _ => {}
        }
    }
    assert!(
        cs.all_text().contains("STDIN=[5a]"),
        "OSC 52 `?` query must not inject any PTY reply; got {:?}",
        cs.all_text()
    );
    assert_eq!(
        clip_events,
        vec![
            ("c".into(), "hello clipboard".into()),
            ("p".into(), "primary text".into()),
            ("c".into(), String::new()),
            ("c".into(), "after-drop".into()),
        ]
    );

    // Verify `raw` subscriber received STDIN=[5a] in OUTPUT and ZERO Event::Clipboard frames.
    let mut rq = FrameQueue::new();
    let mut raw_bytes = Vec::new();
    let mut raw_clip_count = 0usize;
    let until = Instant::now() + Duration::from_secs(10);
    while !raw_bytes.windows(b"STDIN=[5a]".len()).any(|w| w == b"STDIN=[5a]") {
        assert!(Instant::now() < until, "raw never saw STDIN=[5a]");
        let f = rq.next_for(&mut raw, h);
        match f.ty {
            ty::OUTPUT => raw_bytes.extend_from_slice(&f.payload[8..]),
            ty::EVENT => {
                if matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Clipboard { .. })) {
                    raw_clip_count += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(raw_clip_count, 0, "Mode::Raw subscriber must not receive Event::Clipboard");

    // Verify suspended `Mode::Cells` subscriber received ZERO Event::Clipboard frames (ping acts
    // as an ordered barrier on its socket).
    let _: Empty = susp.request(Op::Ping).unwrap();
    for f in susp.take_backlog() {
        if f.ty == ty::EVENT {
            assert!(
                !matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Clipboard { .. })),
                "suspended Mode::Cells subscriber must not receive Event::Clipboard"
            );
        }
    }
}
