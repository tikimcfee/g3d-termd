//! Integration tests for protocol 1.11/1.14/1.15/1.16 `CELLS` (`0x86`, feature `cells`), sliding-window
//! `FRAME_ACK` (`0x04`, `W = 3`), leading-edge `pace_hz` token bucket, `set_pace` (feature `pace`),
//! and extended `Modes`. Every test is event-driven and sleep-free.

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

fn sub_cells_paced(
    id: &str,
    role: Role,
    flow: Option<Flow>,
    suspended: Option<bool>,
    pace_hz: Option<u16>,
) -> Subscribe {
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
        pace_hz,
    }
}

fn sub_cells(id: &str, role: Role, flow: Option<Flow>, suspended: Option<bool>) -> Subscribe {
    sub_cells_paced(id, role, flow, suspended, None)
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
        pace_hz: None,
    }
}

/// Deterministic virtual-clock offset file for `G3D_TERMD_TEST_PACE_OFFSET_FILE` (under
/// `test-hooks`): lets tests advance `Owner::pace_now()` atomically with zero wall-clock sleeps.
struct PaceClock {
    path: std::path::PathBuf,
    offset_ms: u64,
}

impl PaceClock {
    const ENV: &'static str = "G3D_TERMD_TEST_PACE_OFFSET_FILE";
    const FILE: &'static str = "pace-offset.txt";

    fn start_daemon(extra_args: &[&str], extra_env: &[(&str, &str)]) -> (Daemon, Self) {
        let mut envs: Vec<(&str, &str)> = extra_env.to_vec();
        envs.push((Self::ENV, Self::FILE));
        let d = Daemon::start_env(extra_args, &envs);
        let clock = Self { path: d.dir.join(Self::FILE), offset_ms: 0 };
        clock.write(0);
        (d, clock)
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.offset_ms = self.offset_ms.saturating_add(delta_ms);
        self.write(self.offset_ms);
    }

    fn write(&self, ms: u64) {
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, format!("{ms}\n")).unwrap();
        std::fs::rename(&tmp, &self.path).unwrap();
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
                if !cf.header.is_view() {
                    c.frame_ack(handle, 1).expect("send FRAME_ACK");
                }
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
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        cmd.env("G3D_TERMD_TEST_SYNC_HOLD_MS", "never");
    });
    let mut c = Client::connect(&d.socket, "cells-rich").unwrap();
    let mut ctrl = Client::connect(&d.socket, "cells-rich-ctrl").unwrap();
    for cli in [&mut c, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("cells-rich.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Stage 0: styles, wide CJK with colored bg, ZWJ emoji cluster, OSC 8 hyperlink (incl. space),
    // OSC 4/10/12 overrides, DECSCNM (?5h), DECSET 2026 (?2026h), mouse button (?1002h) + sgr (?1006h),
    // kitty keyboard (> 5 u), bar cursor (DECSCUSR 6), ending with DONE1 so subscribe captures all
    // Stage 0 modes (including SYNC_ACTIVE == 1 while the daemon hold is still active, before timeout).
    // Stage 1: reset OSC 110, turn off ?5l and ?2026l, overwrite hyperlink row to clear link.
    let script = format!(
        "stty raw -echo; \
         printf '\\033[1;2;3;4:3;58:5:9;38;2;10;20;30;48;5;4mA\\033[0m'; \
         printf '\\033[41m你好\\033[0m'; \
         printf '👨‍👩‍👧‍👦\\r\\n'; \
         printf '\\033]4;1;rgb:ff/11/22\\007\\033]10;#aabbcc\\007\\033]12;#010203\\007'; \
         printf '\\033[?5h\\033[?2026h\\033[?1002h\\033[?1006h\\033[>5u\\033[6 q'; \
         printf '\\033]8;;https://example.org/x\\033\\\\link \\033]8;;\\033\\\\DONE1\\r\\n'; \
         read -r _ < '{g}'; \
         printf '\\033]110\\007\\033[?5l\\033[?2026l\\033[2;1H\\033[2KCLEAN2'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "rich", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "rich", "DONE1");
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
    let (d, mut clock) = PaceClock::start_daemon(
        &["--idle-exit", "0", "--lossy-queue", "16384", "--status-min-interval-ms", "10", "--status-interval-ms", "10"],
        &[],
    );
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

    // Phase 1 (D1 + T2): Exhaust `slow`'s initial W=3 window (FULL + PRE_1 + PRE_2 -> window == 0),
    // then flood distinct title events + screen lines so zero CELLS frames are queued or dropped
    // during the flood (only EVENT state frames overflow the lossy queue). Verifies `EVENT lagged`
    // reports `dropped == 0` and `"0 B skipped"`, and the resync FULL resets window to 3 and
    // consumes 1 slot (`3 -> 2`) so 2 more updates send and the 3rd pauses until `FRAME_ACK(1)`.
    // Phase 2 (R3 + J4): Fill the 80x24 screen and alternate owner resizes (zero new PTY bytes!)
    // while `slow` does not read, genuinely dropping queued `CELLS (FULL)` frames (`Kind::Data`)
    // and verifying `EVENT lagged` reports `dropped > 0` and resyncs with window `3 -> 2`.
    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; \
         i=1; while [ $i -le 12000 ]; do \
           printf '\\033]2;lag_title_%06d_0123456789abcdef\\007F%06d\\r\\n' $i $i; \
           i=$((i+1)); \
         done; \
         printf '\\033]2;after-lag\\007FLOOD_DONE\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_RESYNC_1\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_RESYNC_2\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_RESYNC_3\\r\\n'; \
         read -r _ < '{g}'; \
         j=1; while [ $j -le 24 ]; do \
           printf 'P2_ROW_%02d_0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\\r\\n' $j; \
           j=$((j+1)); \
         done; \
         printf 'PHASE2_FILLED\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_P2_1\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_P2_2\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_P2_3\\r\\n'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "lag", &["sh", "-c", &script], 80, 24);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "lag", "READY");

    let _: SubscribeReply =
        slow.request(Op::Subscribe(sub_cells("lag", Role::Watch, Some(Flow::Lossy), None))).unwrap();
    let mut s = MiniScreen::new();
    let mut q = FrameQueue::new();
    // Read initial FULL (window 3 -> 2) and 2 pre-flood updates (2 -> 1 -> 0) WITHOUT sending FRAME_ACK.
    let (init_f, _) = next_cells_no_ack(&mut slow, &mut q, h);
    assert!(init_f.header.is_full());
    s.apply(&init_f);
    assert!(s.all_text().contains("READY"));
    for marker in ["PRE_1", "PRE_2"] {
        gate_fd.write_all(b"pre\n").unwrap();
        gate_fd.flush().unwrap();
        let (pf, _) = next_cells_no_ack(&mut slow, &mut q, h);
        s.apply(&pf);
        assert!(s.all_text().contains(marker));
    }

    // Also subscribe `ctrl` (`Mode::None`, `Role::Own` so Phase 2 can trigger resize FULLs).
    let sctrl: SubscribeReply = ctrl
        .request(Op::Subscribe(Subscribe {
            id: "lag".into(),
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
            pace_hz: None,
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

    // Now drain `slow` WITHOUT sending FRAME_ACK: MUST observe EVENT lagged (first lag strictly
    // `dropped == 0`!) -> EVENT state -> CELLS (FULL) and converge to FLOOD_DONE.
    let mut lag_count = 0usize;
    let mut state_after_lagged = false;
    let mut full_after_lagged = false;
    let until = Instant::now() + Duration::from_secs(15);
    while !s.all_text().contains("FLOOD_DONE") || !full_after_lagged {
        assert!(Instant::now() < until, "slow client never converged; lag_count={lag_count} full={full_after_lagged}");
        let f = q.next_for(&mut slow, h);
        match f.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Lagged { dropped, .. } => {
                    lag_count += 1;
                    if lag_count == 1 {
                        assert_eq!(
                            dropped, 0,
                            "first lag at window 0 (events only) must not count held output as dropped"
                        );
                    } else {
                        // A second lag mid-flood can only drop lag #1's resync FULL (~1-4 KiB),
                        // never the ~500 KiB of held PTY output.
                        assert!(dropped < 32_768, "held PTY output leaked into lagged.dropped: {dropped}");
                    }
                    state_after_lagged = false;
                    full_after_lagged = false;
                }
                Event::State(_) if lag_count > 0 && !full_after_lagged => {
                    state_after_lagged = true;
                }
                _ => {}
            },
            ty::CELLS => {
                let cf = decode_cells(&f.payload).unwrap();
                if lag_count > 0 && !full_after_lagged {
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
    assert!(lag_count > 0, "test must genuinely trip lossy lag on Mode::Cells");
    assert!(full_after_lagged, "lagged Mode::Cells sub must receive resync CELLS (FULL)");
    assert!(s.all_text().contains("FLOOD_DONE"));

    // Status error record for `lagged` must report `0 B skipped` when only lag #1 fired (not held
    // PTY bytes).
    let st: StatusReply = ctrl.request(Op::Status).unwrap();
    let lag_err = st
        .status
        .errors
        .iter()
        .find(|e| e.code == "lagged" && e.id.as_deref() == Some("lag"))
        .expect("lagged error record");
    if lag_count == 1 {
        assert!(lag_err.message.contains("0 B skipped"), "unexpected lagged error message: {}", lag_err.message);
    }

    // T2 (1.15): resync FULL reset window to 3 and consumed 1 slot (`3 -> 2`), so 2 rapid updates
    // flow immediately without FRAME_ACK (`2 -> 1 -> 0`) and the 3rd waits at window == 0 even with
    // full pace tokens.
    for marker in ["AFTER_RESYNC_1", "AFTER_RESYNC_2"] {
        gate_fd.write_all(b"after\n").unwrap();
        gate_fd.flush().unwrap();
        let (af, _) = next_cells_no_ack(&mut slow, &mut q, h);
        s.apply(&af);
        assert!(s.all_text().contains(marker));
    }
    clock.advance_ms(500);
    gate_fd.write_all(b"after3\n").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "lag", "AFTER_RESYNC_3");
    let (held_after_resync, _) = sync_and_drain(&mut slow, &mut q, h);
    assert!(
        held_after_resync.is_empty(),
        "4th un-acked frame after resync must pause at window 0: {held_after_resync:?}"
    );
    slow.frame_ack(h, 1).unwrap();
    let (after_f, _) = next_cells_no_ack(&mut slow, &mut q, h);
    s.apply(&after_f);
    assert!(s.all_text().contains("AFTER_RESYNC_3"));

    // Phase 2 (R3 + J4): fill the 80x24 screen, then stop reading on `slow` while `ctrl` alternates
    // resizes (79x24 <-> 80x24) with ZERO new PTY bytes written. Each resize queues a forced ~12 KiB
    // CELLS (FULL) (`Kind::Data`), overflowing `slow`'s socket + lossy queue and genuinely dropping
    // CELLS frames (`LagState::Cells(n > 0)`). The queue's 16 KiB hold one FULL and its ~0.4 KiB
    // `EVENT state`, so it is always the next FULL that overflows it, never an event, whatever the
    // system's socket buffer holds (8 KiB on macOS).
    gate_fd.write_all(b"fill\n").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "lag", "PHASE2_FILLED");
    slow.frame_ack(h, 1).unwrap();
    let (p2_init, _) = next_cells_no_ack(&mut slow, &mut q, h);
    s.apply(&p2_init);
    assert!(s.all_text().contains("PHASE2_FILLED"));

    let st_before_p2: StatusReply = ctrl.request(Op::Status).unwrap();
    let lags_before_p2 = st_before_p2
        .status
        .terminals
        .iter()
        .find(|t| t.id == "lag")
        .unwrap()
        .subscribers
        .iter()
        .find(|sub| sub.mode == Mode::Cells)
        .unwrap()
        .lags;

    let mut lagged_phase2 = false;
    for step in 0..250u32 {
        let cols = if step % 2 == 0 { 79 } else { 80 };
        let _: Empty = ctrl.request(Op::Resize(Resize { handle: h, cols, rows: 24 })).unwrap();
        let st_p2: StatusReply = ctrl.request(Op::Status).unwrap();
        if st_p2.status.terminals.iter().any(|t| {
            t.id == "lag"
                && t.subscribers.iter().any(|sub| sub.mode == Mode::Cells && (sub.lagging || sub.lags > lags_before_p2))
        }) {
            lagged_phase2 = true;
            break;
        }
    }
    assert!(lagged_phase2, "Phase 2 resize CELLS (FULL) burst must trip lossy lag on `slow`");

    // Drain `slow` WITHOUT sending FRAME_ACK: MUST observe EVENT lagged with `dropped > 0`
    // (wire bytes of dropped CELLS frames even though zero new PTY bytes were produced!),
    // followed by EVENT state -> resync CELLS (FULL) (via J4 window reset).
    let mut saw_lagged_p2 = false;
    let mut dropped_p2 = 0u64;
    let mut state_after_p2 = false;
    let mut full_after_p2 = false;
    let until = Instant::now() + Duration::from_secs(15);
    while !full_after_p2 {
        assert!(
            Instant::now() < until,
            "slow never received Phase 2 resync FULL; lagged={saw_lagged_p2} state={state_after_p2}"
        );
        let f = q.next_for(&mut slow, h);
        match f.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Lagged { dropped, .. } => {
                    saw_lagged_p2 = true;
                    dropped_p2 = dropped;
                    state_after_p2 = false;
                    full_after_p2 = false;
                }
                Event::State(_) if saw_lagged_p2 && !full_after_p2 => {
                    state_after_p2 = true;
                }
                _ => {}
            },
            ty::CELLS => {
                let cf = decode_cells(&f.payload).unwrap();
                if saw_lagged_p2 && !full_after_p2 {
                    assert!(state_after_p2, "EVENT state must precede Phase 2 resync CELLS (FULL)");
                    assert!(cf.header.is_full(), "first CELLS after Phase 2 EVENT lagged must be FULL");
                    full_after_p2 = true;
                }
                s.apply(&cf);
            }
            other => panic!("unexpected frame {other:#x}"),
        }
    }
    assert!(saw_lagged_p2 && full_after_p2);
    assert!(
        dropped_p2 > 0,
        "dropping queued CELLS frames must report positive dropped wire bytes even with zero new PTY output"
    );
    assert!(s.all_text().contains("PHASE2_FILLED"));

    // And Phase 2 resync FULL reset window to 3 and consumed 1 slot (`3 -> 2`): 2 updates send,
    // 3rd pauses at window == 0 until FRAME_ACK(1).
    for marker in ["AFTER_P2_1", "AFTER_P2_2"] {
        gate_fd.write_all(b"after2\n").unwrap();
        gate_fd.flush().unwrap();
        let (af, _) = next_cells_no_ack(&mut slow, &mut q, h);
        s.apply(&af);
        assert!(s.all_text().contains(marker));
    }
    clock.advance_ms(500);
    gate_fd.write_all(b"after2_3\n").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "lag", "AFTER_P2_3");
    let (held_p2, _) = sync_and_drain(&mut slow, &mut q, h);
    assert!(held_p2.is_empty(), "4th un-acked frame after Phase 2 resync must pause at window 0: {held_p2:?}");
    slow.frame_ack(h, 1).unwrap();
    let (after2_f, _) = next_cells_no_ack(&mut slow, &mut q, h);
    s.apply(&after2_f);
    assert!(s.all_text().contains("AFTER_P2_3"));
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
            pace_hz: None,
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
            cells.frame_ack(h, 1).unwrap();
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
            ty::CELLS => {
                cs.apply(&decode_cells(&f.payload).unwrap());
                cells.frame_ack(h, 1).unwrap();
            }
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
            ty::CELLS => {
                cs.apply(&decode_cells(&f.payload).unwrap());
                cells.frame_ack(h, 1).unwrap();
            }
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
    let marker = b"STDIN=[5a]";
    // Where the marker could still begin: the output is over 1 MiB, in 1 KiB frames on macOS, so
    // each frame must not search all of it again.
    let mut from = 0;
    while !raw_bytes[from..].windows(marker.len()).any(|w| w == marker) {
        from = raw_bytes.len().saturating_sub(marker.len() - 1);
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

/// Helper: polls `Op::Capture` on `ctrl` until the terminal's live plain text contains `needle`.
fn wait_capture_contains(ctrl: &mut Client, id: &str, needle: &str) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let cap: CaptureReply = ctrl
            .request(Op::Capture(Capture { id: id.into(), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        if cap.text.contains(needle) {
            return;
        }
        assert!(Instant::now() < until, "timed out waiting for capture to contain {needle:?}; got {:?}", cap.text);
        std::thread::yield_now();
    }
}

/// Helper: drains every frame already queued ahead of an `Op::Sync` barrier on `c` and returns
/// `(cells_frames, events)` for `handle` (without sending any `FRAME_ACK`).
fn sync_and_drain(c: &mut Client, q: &mut FrameQueue, handle: u32) -> (Vec<CellsFrame>, Vec<Event>) {
    let _: SyncReply = c.request(Op::Sync(HandleOnly { handle })).unwrap();
    for f in c.take_backlog() {
        q.buf.push_back(f);
    }
    let mut cells = Vec::new();
    let mut events = Vec::new();
    let mut remaining = std::collections::VecDeque::new();
    while let Some(f) = q.buf.pop_front() {
        if f.stream != handle {
            remaining.push_back(f);
            continue;
        }
        match f.ty {
            ty::CELLS => cells.push(decode_cells(&f.payload).expect("valid CELLS")),
            ty::EVENT => events.push(serde_json::from_slice(&f.payload).expect("valid EVENT")),
            other => panic!("unexpected frame {other:#x} on mode:cells handle"),
        }
    }
    q.buf = remaining;
    (cells, events)
}

/// Helper: reads frames on `handle` until one `CELLS` frame arrives (WITHOUT auto-sending FRAME_ACK).
fn next_cells_no_ack(c: &mut Client, q: &mut FrameQueue, handle: u32) -> (CellsFrame, Vec<Event>) {
    let until = Instant::now() + Duration::from_secs(15);
    let mut events = Vec::new();
    loop {
        assert!(Instant::now() < until, "timed out waiting for next CELLS frame");
        let f = q.next_for(c, handle);
        match f.ty {
            ty::CELLS => return (decode_cells(&f.payload).expect("valid CELLS"), events),
            ty::EVENT => events.push(serde_json::from_slice(&f.payload).expect("valid EVENT")),
            other => panic!("unexpected frame {other:#x} on mode:cells handle"),
        }
    }
}

/// (1.15) IO sliding window (`W = 3`) end-to-end:
/// - Idle keystroke / first output sends immediately at 0 ms.
/// - Rapid burst of 3 updates sends immediately at 0 ms without waiting for `FRAME_ACK`.
/// - 4th un-acked update pauses at `cells_inflight_window == 0` even when `pace_tokens` is full (`3.0`),
///   while `EVENT` frames (`state`/title, `bell`, `clipboard`) are NEVER held.
/// - `FRAME_ACK(2)` replenishes 2 slots (not 1, not 3), and `FRAME_ACK(10)` saturates at `W = 3`.
/// - Quiet `FRAME_ACK(1)` preserves an open slot (zero frames until next output).
/// - Forced `FULL`s (`repaint`, `resize`, `view` back to live) bypass `cells_inflight_window == 0` AND
///   consume 1 slot; `FULL | VIEW` and no-op `view` leave `cells_inflight_window` untouched.
#[test]
fn cells_sliding_window_burst_of_three_pauses_fourth_and_frame_ack_replenishes() {
    let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
    let mut c = Client::connect(&d.socket, "cells-window").unwrap();
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    for cli in [&mut c, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    assert_eq!(c.welcome.proto, PROTO);
    assert!(c.welcome.features.iter().any(|f| f == "pace"));

    let gate = d.dir.join("window-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         i=1; while [ $i -le 12 ]; do printf 'HIST_%02d\\r\\n' $i; i=$((i+1)); done; \
         printf 'INIT_SCREEN\\r\\n'; \
         b=$(dd bs=1 count=1 2>/dev/null); printf 'KEY_%s\\r\\n' \"$b\"; \
         read -r _ < '{g}'; printf 'BURST_2\\r\\n'; \
         read -r _ < '{g}'; printf 'BURST_3\\r\\n'; \
         read -r _ < '{g}'; printf '\\033]2;zero_win_title\\007\\007\\033]52;c;Y2xpcA==\\007FOURTH_PAUSED\\r\\n'; \
         read -r _ < '{g}'; printf 'FIFTH_FROM_ACK2\\r\\n'; \
         read -r _ < '{g}'; printf 'SIXTH_PAUSED\\r\\n'; \
         read -r _ < '{g}'; printf 'CAP_2\\r\\n'; \
         read -r _ < '{g}'; printf 'CAP_3\\r\\n'; \
         read -r _ < '{g}'; printf 'CAP_4_PAUSED\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_QUIET\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_FORCED_REPAINT\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_FORCED_RESIZE\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_VIEW_LIVE\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_NOOP_VIEW\\r\\n'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "win", &["sh", "-c", &script], 40, 8);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "win", "INIT_SCREEN");

    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("win", Role::Own, None, None))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();

    // Initial FULL consumes 1 of 3 (`window: 3 -> 2`, `tokens: 3.0 -> 2.0`). Ack it and refill
    // virtual clock so we start cleanly from idle with `window == 3` and `tokens == 3.0`.
    let (init_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(init_f.header.is_full());
    s.apply(&init_f);
    assert!(s.all_text().contains("INIT_SCREEN"));
    c.frame_ack(h, 1).unwrap();
    clock.advance_ms(500);

    // 1. Idle keystroke / first output sends immediately at 0 ms (`window: 3 -> 2`, `tokens: 3.0 -> 2.0`).
    c.input(h, b"X").unwrap();
    wait_capture_contains(&mut ctrl, "win", "KEY_X");
    let (f_key_list, _) = sync_and_drain(&mut c, &mut q, h);
    assert_eq!(f_key_list.len(), 1, "idle keystroke must flush immediately without waiting");
    s.apply(&f_key_list[0]);
    assert!(s.all_text().contains("KEY_X"));

    // 2. Updates 2 & 3 of a rapid 3-update burst flush immediately at 0 ms WITHOUT sending FRAME_ACK
    //    (`window: 2 -> 1 -> 0`, `tokens: 2.0 -> 1.0 -> 0.0`).
    for marker in ["BURST_2", "BURST_3"] {
        writeln!(gate_fd, "go").unwrap();
        gate_fd.flush().unwrap();
        wait_capture_contains(&mut ctrl, "win", marker);
        let (fl, _) = sync_and_drain(&mut c, &mut q, h);
        assert_eq!(fl.len(), 1, "rapid burst update {marker} must flush immediately without FRAME_ACK");
        s.apply(&fl[0]);
        assert!(s.all_text().contains(marker));
    }

    // 3. Refill pace tokens to 3.0 via virtual clock so ONLY `cells_inflight_window == 0` gates output.
    //    4th un-acked update MUST pause while EVENTs (`state`, `bell`, `clipboard`) still flow!
    clock.advance_ms(500);
    writeln!(gate_fd, "4").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "FOURTH_PAUSED");

    let (held_cells, evs) = sync_and_drain(&mut c, &mut q, h);
    assert!(held_cells.is_empty(), "4th un-acked update must pause at window == 0; got {held_cells:?}");
    assert!(
        evs.iter().any(|e| matches!(e, Event::State(st) if st.title == "zero_win_title")),
        "EVENT state must never be held at window == 0: {evs:?}"
    );
    assert!(evs.iter().any(|e| matches!(e, Event::Bell)), "EVENT bell must never be held at window == 0: {evs:?}");
    assert!(
        evs.iter().any(|e| matches!(e, Event::Clipboard { selection, text } if selection == "c" && text == "clip")),
        "EVENT clipboard must never be held at window == 0: {evs:?}"
    );

    // 4. `FRAME_ACK(2)` replenishes 2 slots (`window: 0 -> 2`): 4th AND 5th updates send without
    //    another FRAME_ACK, and 6th pauses at `window == 0` (while `tokens == 1.0 >= 1.0`!).
    c.frame_ack(h, 2).unwrap();
    let (f4, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f4);
    assert!(s.all_text().contains("FOURTH_PAUSED"));

    writeln!(gate_fd, "5").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "FIFTH_FROM_ACK2");
    let (f5_list, _) = sync_and_drain(&mut c, &mut q, h);
    assert_eq!(f5_list.len(), 1, "FRAME_ACK(2) must replenish a 2nd slot for FIFTH_FROM_ACK2");
    s.apply(&f5_list[0]);
    assert!(s.all_text().contains("FIFTH_FROM_ACK2"));

    writeln!(gate_fd, "6").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "SIXTH_PAUSED");
    let (held6, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held6.is_empty(), "FRAME_ACK(2) must not open a 3rd slot; SIXTH_PAUSED leaked: {held6:?}");

    // 5. `FRAME_ACK(10)` saturates strictly at `W = 3`: SIXTH_PAUSED + CAP_2 + CAP_3 send (`3 -> 0`),
    //    and CAP_4_PAUSED pauses at `window == 0` even after tokens refill to 3.0.
    clock.advance_ms(500);
    c.frame_ack(h, 10).unwrap();
    let (f6, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f6);
    assert!(s.all_text().contains("SIXTH_PAUSED"));
    for marker in ["CAP_2", "CAP_3"] {
        writeln!(gate_fd, "cap").unwrap();
        gate_fd.flush().unwrap();
        wait_capture_contains(&mut ctrl, "win", marker);
        let (fl, _) = sync_and_drain(&mut c, &mut q, h);
        assert_eq!(fl.len(), 1, "window slot should deliver {marker} immediately");
        s.apply(&fl[0]);
        assert!(s.all_text().contains(marker));
    }
    clock.advance_ms(500);
    writeln!(gate_fd, "cap4").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "CAP_4_PAUSED");
    let (held_cap4, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held_cap4.is_empty(), "FRAME_ACK(10) must saturate at W = 3 so CAP_4_PAUSED waits: {held_cap4:?}");

    c.frame_ack(h, 1).unwrap();
    let (f_cap4, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f_cap4);
    assert!(s.all_text().contains("CAP_4_PAUSED"));

    // 6. Quiet `FRAME_ACK(1)` while idle stays at `window == 1` (zero frames now, 1 immediate send on next output).
    c.frame_ack(h, 1).unwrap();
    let (quiet_cells, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(quiet_cells.is_empty(), "no CELLS frame on quiet FRAME_ACK");
    writeln!(gate_fd, "quiet").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "AFTER_QUIET");
    let (f_quiet, _) = sync_and_drain(&mut c, &mut q, h);
    assert_eq!(f_quiet.len(), 1);
    s.apply(&f_quiet[0]);
    assert!(s.all_text().contains("AFTER_QUIET"));

    // 7. Forced FULL (`Op::Repaint`) while `window == 1`: bypasses wait AND consumes `1 -> 0`.
    clock.advance_ms(500);
    c.frame_ack(h, 1).unwrap();
    let _: Empty = c.request(Op::Repaint(RepaintOp { handle: h, history_rows: None })).unwrap();
    let (rep_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(rep_f.header.is_full());
    s.apply(&rep_f);

    writeln!(gate_fd, "rep").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "AFTER_FORCED_REPAINT");
    let (held_after_rep, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held_after_rep.is_empty(), "forced repaint FULL must consume window 1 -> 0; got {held_after_rep:?}");

    // 8. Forced FULL (`Op::Resize`) at `window == 0` bypasses wait; at `window == 1` consumes `1 -> 0`.
    let _: Empty = c.request(Op::Resize(Resize { handle: h, cols: 50, rows: 10 })).unwrap();
    let (rz0_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(rz0_f.header.is_full() && (rz0_f.header.cols, rz0_f.header.rows) == (50, 10));
    s.apply(&rz0_f);
    assert!(s.all_text().contains("AFTER_FORCED_REPAINT"));

    clock.advance_ms(500);
    c.frame_ack(h, 1).unwrap();
    let (rz_quiet, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(rz_quiet.is_empty());
    let _: Empty = c.request(Op::Resize(Resize { handle: h, cols: 48, rows: 9 })).unwrap();
    let (rz1_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(rz1_f.header.is_full() && (rz1_f.header.cols, rz1_f.header.rows) == (48, 9));
    s.apply(&rz1_f);

    writeln!(gate_fd, "rz").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "AFTER_FORCED_RESIZE");
    let (held_after_rz, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held_after_rz.is_empty(), "forced resize FULL must consume window 1 -> 0; got {held_after_rz:?}");
    c.frame_ack(h, 1).unwrap();
    let (f_rz, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f_rz);
    assert!(s.all_text().contains("AFTER_FORCED_RESIZE"));

    // 9. Repeated scrollback `Op::View` works at `window == 0` AND preserves `window == 1`;
    //    returning to live sends forced FULL consuming `1 -> 0`; no-op `View` preserves `window == 1`.
    let vr1: ViewReply = c.request(Op::View(View { handle: h, delta: Some(2), live: None })).unwrap();
    assert!(vr1.offset > 0);
    let (vf1, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(vf1.header.is_full() && vf1.header.is_view());
    c.frame_ack(h, 1).unwrap();
    let vr2: ViewReply = c.request(Op::View(View { handle: h, delta: Some(2), live: None })).unwrap();
    assert!(vr2.offset >= vr1.offset);
    let (vf2, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(vf2.header.is_full() && vf2.header.is_view());
    // `FULL | VIEW` left `window == 1`; now returning to live consumes `1 -> 0`.
    clock.advance_ms(500);
    let vl: ViewReply = c.request(Op::View(View { handle: h, delta: None, live: Some(true) })).unwrap();
    assert_eq!(vl.offset, 0);
    let (live_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(live_f.header.is_full() && !live_f.header.is_view());
    s.apply(&live_f);

    writeln!(gate_fd, "vl").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "AFTER_VIEW_LIVE");
    let (held_after_view, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held_after_view.is_empty(), "forced view->live FULL must consume window 1 -> 0; got {held_after_view:?}");
    c.frame_ack(h, 1).unwrap();
    let (f_vl, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f_vl);
    assert!(s.all_text().contains("AFTER_VIEW_LIVE"));

    clock.advance_ms(500);
    c.frame_ack(h, 1).unwrap();
    let vl_noop: ViewReply = c.request(Op::View(View { handle: h, delta: None, live: Some(true) })).unwrap();
    assert_eq!(vl_noop.offset, 0);
    let (noop_cells, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(noop_cells.is_empty(), "no-op view while live must emit no CELLS");
    writeln!(gate_fd, "noop").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "win", "AFTER_NOOP_VIEW");
    let (f_noop, _) = sync_and_drain(&mut c, &mut q, h);
    assert_eq!(f_noop.len(), 1, "no-op view must preserve open window slot");
    s.apply(&f_noop[0]);
    assert!(s.all_text().contains("AFTER_NOOP_VIEW"));
}

/// (1.15) Leading-edge `pace_hz` token bucket + dynamic `Op::SetPace`:
/// - Part A (deterministic `PaceClock`, zero sleeps): sustained output with ample `FRAME_ACK`
///   (`cells_inflight_window == 3`) holds & coalesces intermediate mutations at `pace_hz` (1 Hz), updates
///   dynamically via `Op::SetPace` (single handle and `all: true`), and refills at the old rate
///   first before applying the new rate (never retroactively minting tokens).
/// - Part B (real `Owner::run` `poll()` timer folding, zero sleeps in test): an idle owner wakes
///   from `cells_pace_due` (~20 ms at 50 Hz, well under the 500 ms idle fallback) with zero
///   client commands or PTY traffic after the update.
#[test]
fn cells_token_bucket_paces_sustained_output_coalesces_and_updates_on_set_pace() {
    // Part A: deterministic virtual clock.
    {
        let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
        let mut c = Client::connect(&d.socket, "pace-client").unwrap();
        let mut ctrl = Client::connect(&d.socket, "pace-ctrl").unwrap();
        for cli in [&mut c, &mut ctrl] {
            cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        }

        let g1 = d.dir.join("pace-g1.fifo");
        let g2 = d.dir.join("pace-g2.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&g1).status().unwrap().success());
        assert!(std::process::Command::new("mkfifo").arg(&g2).status().unwrap().success());
        let mut fd1 = std::fs::OpenOptions::new().read(true).write(true).open(&g1).unwrap();
        let mut fd2 = std::fs::OpenOptions::new().read(true).write(true).open(&g2).unwrap();

        let s1_cmd = format!(
            "stty raw -echo; printf 'P1_INIT\\r\\n'; \
             read -r _ < '{g}'; printf 'P1_B1\\r\\n'; \
             read -r _ < '{g}'; printf 'P1_B2\\r\\n'; \
             read -r _ < '{g}'; printf 'COAL_1\\r\\n'; \
             read -r _ < '{g}'; printf 'COAL_2\\r\\n'; \
             read -r _ < '{g}'; printf 'COAL_3\\r\\n'; \
             read -r _ < '{g}'; printf 'AFTER_SET_PACE\\r\\n'; \
             read -r _ < '{g}'; printf 'ALL_B1\\r\\n'; \
             read -r _ < '{g}'; printf 'ALL_B2\\r\\n'; \
             read -r _ < '{g}'; printf 'ALL_B3\\r\\n'; \
             read -r _ < '{g}'; printf 'ALL_PACED_1\\r\\n'; \
             exec sleep 100",
            g = g1.display(),
        );
        let s2_cmd = format!(
            "stty raw -echo; printf 'P2_INIT\\r\\n'; \
             read -r _ < '{g}'; printf 'P2_B1\\r\\n'; \
             read -r _ < '{g}'; printf 'P2_B2\\r\\n'; \
             read -r _ < '{g}'; printf 'ALL_PACED_2\\r\\n'; \
             exec sleep 100",
            g = g2.display(),
        );
        let t1 = create(&mut ctrl, "p1", &["sh", "-c", &s1_cmd], 40, 8);
        let t2 = create(&mut ctrl, "p2", &["sh", "-c", &s2_cmd], 40, 8);
        wait_capture_contains(&mut ctrl, "p1", "P1_INIT");
        wait_capture_contains(&mut ctrl, "p2", "P2_INIT");

        // Subscribe to p1 at 1 Hz (`1000 ms` per token) and ack every frame so `cells_inflight_window == 3`.
        let _: SubscribeReply =
            c.request(Op::Subscribe(sub_cells_paced("p1", Role::Own, None, None, Some(1)))).unwrap();
        let mut q1 = FrameQueue::new();
        let mut sc1 = MiniScreen::new();

        // Initial FULL (`tokens: 3.0 -> 2.0`), then P1_B1 (`2.0 -> 1.0`) and P1_B2 (`1.0 -> 0.0`)
        // all flush at 0 ms. Ack every frame so `cells_inflight_window` stays at 3!
        let (init1, _) = next_cells_no_ack(&mut c, &mut q1, t1.handle);
        sc1.apply(&init1);
        c.frame_ack(t1.handle, 1).unwrap();
        for marker in ["P1_B1", "P1_B2"] {
            writeln!(fd1, "go").unwrap();
            fd1.flush().unwrap();
            wait_capture_contains(&mut ctrl, "p1", marker);
            let (fl, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
            assert_eq!(fl.len(), 1, "burst update {marker} must flush immediately");
            sc1.apply(&fl[0]);
            c.frame_ack(t1.handle, 1).unwrap();
        }
        // Barrier so daemon drained FRAME_ACK(1) and holds `cells_inflight_window == 3, tokens ≈ 0.0`.
        let (q_clean, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert!(q_clean.is_empty());

        // Emit 3 updates (COAL_1, COAL_2, COAL_3) while `cells_inflight_window == 3`: token bucket @ 1 Hz
        // MUST hold and coalesce all three!
        for marker in ["COAL_1", "COAL_2", "COAL_3"] {
            writeln!(fd1, "c").unwrap();
            fd1.flush().unwrap();
            wait_capture_contains(&mut ctrl, "p1", marker);
        }
        let (held0, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert!(held0.is_empty(), "1 Hz bucket must hold sustained updates despite window == 3: {held0:?}");

        // Halfway (+500 ms -> ~0.5 tokens < 1.0): still held!
        clock.advance_ms(500);
        let (held500, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert!(held500.is_empty(), "at +500 ms (0.5 tokens @ 1 Hz) updates must stay held: {held500:?}");

        // At +1000 ms (1.0 tokens): ONE coalesced delta flushes containing COAL_3!
        clock.advance_ms(500);
        let (flushed, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert_eq!(flushed.len(), 1, "expected 1 coalesced CELLS frame at 1 Hz; got {}", flushed.len());
        sc1.apply(&flushed[0]);
        assert!(sc1.all_text().contains("COAL_3"));
        c.frame_ack(t1.handle, 1).unwrap();

        // Dynamic Op::SetPace (single handle): trigger AFTER_SET_PACE (held at 1 Hz), advance
        // +100 ms (0.1 tokens at 1 Hz), then switch to 100 Hz (10 ms/token).
        writeln!(fd1, "sp").unwrap();
        fd1.flush().unwrap();
        wait_capture_contains(&mut ctrl, "p1", "AFTER_SET_PACE");
        clock.advance_ms(100);
        let _: Empty = c.request(Op::SetPace(SetPace { handle: Some(t1.handle), all: None, hz: 100 })).unwrap();
        // Raising 1 -> 100 Hz must refill at the OLD 1 Hz rate first (0.1 < 1.0, still held!).
        let (held_sp, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert!(
            held_sp.is_empty(),
            "raising 1 -> 100 Hz must not retroactively mint tokens from prior 100 ms: {held_sp:?}"
        );
        // Advancing +10 ms at 100 Hz adds 1.0 token -> 1.1 >= 1.0 -> flushes immediately!
        clock.advance_ms(10);
        let (flushed_sp, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        assert_eq!(flushed_sp.len(), 1, "AFTER_SET_PACE must flush after +10 ms at 100 Hz");
        sc1.apply(&flushed_sp[0]);
        assert!(sc1.all_text().contains("AFTER_SET_PACE"));
        c.frame_ack(t1.handle, 1).unwrap();

        // Dynamic Op::SetPace (`all: true`): subscribe to p2 at 100 Hz, refill p1 burst, exhaust
        // bursts on BOTH p1 and p2, then set `all: true, hz: 2` (500 ms/token) and verify BOTH
        // hold at +250 ms and flush at +500 ms!
        clock.advance_ms(500); // p1 refills to 3.0 tokens
        let _: SubscribeReply =
            c.request(Op::Subscribe(sub_cells_paced("p2", Role::Own, None, None, Some(100)))).unwrap();
        let mut q2 = FrameQueue::new();
        let mut sc2 = MiniScreen::new();
        let (init2, _) = next_cells_no_ack(&mut c, &mut q2, t2.handle);
        sc2.apply(&init2);
        c.frame_ack(t2.handle, 1).unwrap();

        for marker in ["ALL_B1", "ALL_B2", "ALL_B3"] {
            writeln!(fd1, "b").unwrap();
            fd1.flush().unwrap();
            wait_capture_contains(&mut ctrl, "p1", marker);
            let (fl, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
            assert_eq!(fl.len(), 1);
            sc1.apply(&fl[0]);
            c.frame_ack(t1.handle, 1).unwrap();
        }
        for marker in ["P2_B1", "P2_B2"] {
            writeln!(fd2, "b").unwrap();
            fd2.flush().unwrap();
            wait_capture_contains(&mut ctrl, "p2", marker);
            let (fl, _) = sync_and_drain(&mut c, &mut q2, t2.handle);
            assert_eq!(fl.len(), 1);
            sc2.apply(&fl[0]);
            c.frame_ack(t2.handle, 1).unwrap();
        }

        let _: Empty = c.request(Op::SetPace(SetPace { handle: None, all: Some(true), hz: 2 })).unwrap();
        writeln!(fd1, "a1").unwrap();
        fd1.flush().unwrap();
        writeln!(fd2, "a2").unwrap();
        fd2.flush().unwrap();
        wait_capture_contains(&mut ctrl, "p1", "ALL_PACED_1");
        wait_capture_contains(&mut ctrl, "p2", "ALL_PACED_2");

        clock.advance_ms(250);
        assert!(sync_and_drain(&mut c, &mut q1, t1.handle).0.is_empty(), "p1 must hold at +250 ms @ 2 Hz");
        assert!(sync_and_drain(&mut c, &mut q2, t2.handle).0.is_empty(), "p2 must hold at +250 ms @ 2 Hz");

        clock.advance_ms(260);
        let (f_all1, _) = sync_and_drain(&mut c, &mut q1, t1.handle);
        let (f_all2, _) = sync_and_drain(&mut c, &mut q2, t2.handle);
        assert_eq!(f_all1.len(), 1, "p1 must flush at +510 ms @ 2 Hz");
        assert_eq!(f_all2.len(), 1, "p2 must flush at +510 ms @ 2 Hz");
        sc1.apply(&f_all1[0]);
        sc2.apply(&f_all2[0]);
        assert!(sc1.all_text().contains("ALL_PACED_1"));
        assert!(sc2.all_text().contains("ALL_PACED_2"));
    }

    // Part B: real `Owner::run` `poll()` timer folding (NO PaceClock, NO sleeps in test).
    {
        let d = Daemon::start();
        let mut c = Client::connect(&d.socket, "poll-pace").unwrap();
        let mut ctrl = Client::connect(&d.socket, "poll-ctrl").unwrap();
        for cli in [&mut c, &mut ctrl] {
            cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        }
        let gate = d.dir.join("poll-pace.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
        let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();
        let script = format!(
            "stty raw -echo; printf 'INIT\\r\\n'; \
             read -r _ < '{g}'; printf 'B1\\r\\n'; \
             read -r _ < '{g}'; printf 'B2\\r\\n'; \
             read -r _ < '{g}'; printf 'POLL_WAKE_4\\r\\n'; \
             exec sleep 100",
            g = gate.display(),
        );
        let cr = create(&mut ctrl, "pp", &["sh", "-c", &script], 40, 8);
        let h = cr.handle;
        wait_capture_contains(&mut ctrl, "pp", "INIT");

        let _: SubscribeReply =
            c.request(Op::Subscribe(sub_cells_paced("pp", Role::Own, None, None, Some(50)))).unwrap();
        let mut q = FrameQueue::new();
        let mut s = MiniScreen::new();
        let (f0, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&f0);
        c.frame_ack(h, 1).unwrap();
        for _ in 0..2 {
            writeln!(gate_fd, "b").unwrap();
            gate_fd.flush().unwrap();
            let (fb, _) = next_cells_no_ack(&mut c, &mut q, h);
            s.apply(&fb);
            c.frame_ack(h, 1).unwrap();
        }
        // Trigger 4th update and send ZERO commands on `c` — only `cells_pace_due` folded into
        // `Owner::run`'s `poll()` timeout wakes the owner (~20 ms at 50 Hz, well under 500 ms).
        let t_start = Instant::now();
        writeln!(gate_fd, "4").unwrap();
        gate_fd.flush().unwrap();
        let (f4, _) = next_cells_no_ack(&mut c, &mut q, h);
        let elapsed = t_start.elapsed();
        s.apply(&f4);
        assert!(s.all_text().contains("POLL_WAKE_4"));
        assert!(
            elapsed < Duration::from_millis(350),
            "cells_pace_due at 50 Hz should wake poll() well under the 500 ms fallback; took {elapsed:?}"
        );
    }
}

/// (1.15) `Op::Suspend` stops frames (`0 Hz`), discards stale pre-suspend / while-suspended
/// `FRAME_ACK` grants, and unsuspend delivers fresh `CELLS (FULL)` + full window (`W = 3`, minus 1
/// for the unsuspend `FULL`) & burst (`3.0`, minus 1.0 for the unsuspend `FULL`).
#[test]
fn cells_suspend_discards_stale_frame_ack_and_unsuspend_restores_full_window_and_burst() {
    let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
    let mut c = Client::connect(&d.socket, "susp-client").unwrap();
    let mut ctrl = Client::connect(&d.socket, "susp-ctrl").unwrap();
    for cli in [&mut c, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("susp-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();
    let script = format!(
        "stty raw -echo; printf 'INIT\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; printf 'WHILE_SUSPENDED\\r\\n'; \
         read -r _ < '{g}'; printf 'POST_1\\r\\n'; \
         read -r _ < '{g}'; printf 'POST_2\\r\\n'; \
         read -r _ < '{g}'; printf 'POST_3_PAUSED\\r\\n'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "sp", &["sh", "-c", &script], 40, 8);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "sp", "INIT");

    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("sp", Role::Own, None, None))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();

    // Exhaust window to 0 (`FULL` + PRE_1 + PRE_2 without sending FRAME_ACK).
    let (f0, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f0);
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (fp, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&fp);
        assert!(s.all_text().contains(marker));
    }

    // Suspend: stops frames (0 Hz).
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(h), all: None, suspended: true })).unwrap();
    writeln!(gate_fd, "s").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "sp", "WHILE_SUSPENDED");

    // Send stale FRAME_ACK(3) while suspended — must be discarded on drain AND when sent directly
    // ahead of unsuspend (testing both `drain_frame_acks` and `apply_suspend` drain).
    c.frame_ack(h, 3).unwrap();
    let (susp_cells, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(susp_cells.is_empty(), "suspended handle must emit zero CELLS frames");
    c.frame_ack(h, 3).unwrap();

    // Unsuspend: fresh EVENT state + CELLS (FULL) arrives immediately, consuming 1 of 3 (`3 -> 2`,
    // `3.0 -> 2.0`).
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(h), all: None, suspended: false })).unwrap();
    let (un_f, un_evs) = next_cells_no_ack(&mut c, &mut q, h);
    assert!(un_f.header.is_full());
    assert!(un_evs.iter().any(|e| matches!(e, Event::State(st) if !st.you.suspended)));
    s.apply(&un_f);
    assert!(s.all_text().contains("WHILE_SUSPENDED"));

    // 2 rapid post-unsuspend updates flush at 0 ms without FRAME_ACK (`window: 2 -> 1 -> 0`,
    // `tokens: 2.0 -> 1.0 -> 0.0`), proving full window + burst were restored.
    for marker in ["POST_1", "POST_2"] {
        writeln!(gate_fd, "post").unwrap();
        gate_fd.flush().unwrap();
        wait_capture_contains(&mut ctrl, "sp", marker);
        let (fl, _) = sync_and_drain(&mut c, &mut q, h);
        assert_eq!(fl.len(), 1, "post-unsuspend burst {marker} must flush immediately");
        s.apply(&fl[0]);
        assert!(s.all_text().contains(marker));
    }

    // 3rd post-unsuspend update (4th live frame since unsuspend) pauses at `window == 0` even after
    // pace tokens refill — proving the stale FRAME_ACK(3) was discarded!
    clock.advance_ms(500);
    writeln!(gate_fd, "post3").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "sp", "POST_3_PAUSED");
    let (held3, _) = sync_and_drain(&mut c, &mut q, h);
    assert!(held3.is_empty(), "stale pre-suspend FRAME_ACK must not inflate post-unsuspend window: {held3:?}");

    c.frame_ack(h, 1).unwrap();
    let (f3, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&f3);
    assert!(s.all_text().contains("POST_3_PAUSED"));
}

/// (1.15) Validation of `pace_hz` (`1..=1000`, `0` -> `bad_request` directing to `suspend`,
/// `1001` -> `bad_request`) on both `Subscribe` and `Op::SetPace`, plus `SetPace` targeting errors
/// and no-op behavior on `raw`/`none` handles.
#[test]
fn cells_pace_hz_validation_and_set_pace_errors() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "pace-val").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    let t1 = create(&mut c, "pv1", &["sh", "-c", "exec sleep 100"], 40, 8);
    let t_raw = create(&mut c, "pv-raw", &["sh", "-c", "exec sleep 100"], 40, 8);
    let t_none = create(&mut c, "pv-none", &["sh", "-c", "exec sleep 100"], 40, 8);
    let t_unsub = create(&mut c, "pv-unsub", &["sh", "-c", "exec sleep 100"], 40, 8);

    // Subscribe: 0 and 1001 rejected bad_request (0 mentions suspend).
    let err0 = c
        .request::<SubscribeReply>(Op::Subscribe(sub_cells_paced("pv1", Role::Watch, None, None, Some(0))))
        .unwrap_err();
    assert_eq!(err0.code(), Some(code::BAD_REQUEST));
    assert!(err0.to_string().contains("suspend"), "0 Hz error must mention suspend: {err0}");

    let err1001 = c
        .request::<SubscribeReply>(Op::Subscribe(sub_cells_paced("pv1", Role::Watch, None, None, Some(1001))))
        .unwrap_err();
    assert_eq!(err1001.code(), Some(code::BAD_REQUEST));

    // Boundary values 1 and 1000 accepted on Subscribe.
    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells_paced("pv1", Role::Watch, None, None, Some(1)))).unwrap();
    let _: Empty = c.request(Op::Unsubscribe(HandleOnly { handle: t1.handle })).unwrap();
    let _: SubscribeReply =
        c.request(Op::Subscribe(sub_cells_paced("pv1", Role::Watch, None, None, Some(1000)))).unwrap();

    // Op::SetPace invalid hz (per-handle and all: true).
    for sp in [SetPace { handle: Some(t1.handle), all: None, hz: 0 }, SetPace { handle: None, all: Some(true), hz: 0 }]
    {
        let e = c.request::<Empty>(Op::SetPace(sp)).unwrap_err();
        assert_eq!(e.code(), Some(code::BAD_REQUEST));
        assert!(e.to_string().contains("suspend"), "set_pace 0 Hz error must mention suspend: {e}");
    }
    for sp in
        [SetPace { handle: Some(t1.handle), all: None, hz: 1001 }, SetPace { handle: None, all: Some(true), hz: 1001 }]
    {
        let e = c.request::<Empty>(Op::SetPace(sp)).unwrap_err();
        assert_eq!(e.code(), Some(code::BAD_REQUEST));
    }

    // Op::SetPace invalid targeting (neither handle nor all: true, or both).
    for sp in [
        SetPace { handle: None, all: None, hz: 60 },
        SetPace { handle: None, all: Some(false), hz: 60 },
        SetPace { handle: Some(t1.handle), all: Some(true), hz: 60 },
    ] {
        let e = c.request::<Empty>(Op::SetPace(sp)).unwrap_err();
        assert_eq!(e.code(), Some(code::BAD_REQUEST));
    }

    // Unknown and unsubscribed handles.
    let e_unknown = c.request::<Empty>(Op::SetPace(SetPace { handle: Some(99_999), all: None, hz: 60 })).unwrap_err();
    assert_eq!(e_unknown.code(), Some(code::NO_TERMINAL));
    let e_unsub =
        c.request::<Empty>(Op::SetPace(SetPace { handle: Some(t_unsub.handle), all: None, hz: 60 })).unwrap_err();
    assert_eq!(e_unsub.code(), Some(code::NOT_SUBSCRIBED));

    // Mode::Raw and Mode::None handles succeed as no-ops on SetPace.
    let _: SubscribeReply = c.request(Op::Subscribe(sub_raw("pv-raw", Role::Watch))).unwrap();
    let _: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "pv-none".into(),
            mode: Mode::None,
            role: Role::Watch,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }))
        .unwrap();
    let _: Empty = c.request(Op::SetPace(SetPace { handle: Some(t_raw.handle), all: None, hz: 30 })).unwrap();
    let _: Empty = c.request(Op::SetPace(SetPace { handle: Some(t_none.handle), all: None, hz: 30 })).unwrap();
    let _: Empty = c.request(Op::SetPace(SetPace { handle: None, all: Some(true), hz: 60 })).unwrap();
}

/// (1.14/1.15) Fast and slow `Mode::Cells` subscribers share one `CellsTracker` without corrupting
/// each other's deltas: fast viewer A drains every step (clearing Ghostty's dirty bits), while slow
/// viewer B stays at `cells_inflight_window == 0` across in-place edits, edit-before-scroll, a second
/// scroll, and color + reverse-video changes, then catches up bit-exact on one `FRAME_ACK(1)`.
#[test]
fn cells_fast_and_slow_viewers_converge_independently_without_clearing_each_others_dirty_rows() {
    let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
    let mut fast = Client::connect(&d.socket, "fast-240hz").unwrap();
    let mut slow = Client::connect(&d.socket, "slow-eink").unwrap();
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    for cli in [&mut fast, &mut slow, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("multi-rate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         printf 'R0\\r\\nR1\\r\\nR2\\r\\nR3\\r\\nR4\\r\\nR5'; \
         read -r _ < '{g}'; printf '\\033[1;1HR0'; \
         read -r _ < '{g}'; printf '\\033[2;1HR1'; \
         read -r _ < '{g}'; \
         printf '\\033[3;1HR2_EDIT'; \
         read -r _ < '{g}'; \
         printf '\\033[6;3H_MOD\\r\\nR6'; \
         read -r _ < '{g}'; \
         printf '\\r\\nR7\\033]10;#224466\\007\\033[?5h'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "multi", &["sh", "-c", &script], 24, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "multi", "R5");

    let _: SubscribeReply = fast.request(Op::Subscribe(sub_cells("multi", Role::Own, None, None))).unwrap();
    let _: SubscribeReply = slow.request(Op::Subscribe(sub_cells("multi", Role::Watch, None, None))).unwrap();

    let mut qf = FrameQueue::new();
    let mut qs = FrameQueue::new();
    let mut sf = MiniScreen::new();
    let mut ss = MiniScreen::new();

    // Both get initial FULL (`window: 3 -> 2`); `fast` acks, `slow` does not.
    let (fi, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    sf.apply(&fi);
    fast.frame_ack(h, 1).unwrap();
    let (si, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    ss.apply(&si);
    assert_eq!(sf.all_text(), ss.all_text());

    // Exhaust `slow`'s 2 remaining window slots (`2 -> 1 -> 0`) with 2 cursor moves while `fast` acks.
    for _ in 0..2 {
        writeln!(gate_fd, "pre").unwrap();
        gate_fd.flush().unwrap();
        let (f_pre, _) = next_cells_no_ack(&mut fast, &mut qf, h);
        sf.apply(&f_pre);
        fast.frame_ack(h, 1).unwrap();
        let (s_pre, _) = next_cells_no_ack(&mut slow, &mut qs, h);
        ss.apply(&s_pre);
    }
    clock.advance_ms(500);
    let slow_id_before = ss.last_frame_id.unwrap();

    // Run all 3 stages: `fast` receives and acks each stage (3 RenderState::update+clean passes).
    writeln!(gate_fd, "1").unwrap();
    gate_fd.flush().unwrap();
    let _ = wait_cells_until(&mut fast, &mut qf, h, &mut sf, |s, _, _| s.row_text(2) == "R2_EDIT");

    writeln!(gate_fd, "2").unwrap();
    gate_fd.flush().unwrap();
    let _ = wait_cells_until(&mut fast, &mut qf, h, &mut sf, |s, _, _| s.row_text(5) == "R6");

    writeln!(gate_fd, "3").unwrap();
    gate_fd.flush().unwrap();
    let _ = wait_cells_until(&mut fast, &mut qf, h, &mut sf, |s, _, _| {
        s.row_text(5) == "R7"
            && s.colors.fg == ColorSpec::Rgb(0x22, 0x44, 0x66)
            && s.last_header.is_some_and(|hdr| hdr.is_reverse_video())
    });

    // `slow` must have received ZERO CELLS frames across all 3 stages (`cells_inflight_window == 0`).
    let (slow_held, _) = sync_and_drain(&mut slow, &mut qs, h);
    assert!(slow_held.is_empty(), "window-stalled slow viewer received unexpected frames: {slow_held:?}");

    // Now `slow` sends ONE FRAME_ACK(1) -> must catch up in ONE delta frame matching `fast` bit-exact!
    slow.frame_ack(h, 1).unwrap();
    let (catchup, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    assert!(!catchup.header.is_full(), "slow viewer should catch up via scroll delta");
    assert_eq!(catchup.header.frame_id, slow_id_before + 1, "frame_id must advance consecutively");
    assert_eq!(catchup.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));
    ss.apply(&catchup);

    assert_eq!(ss.all_text(), sf.all_text(), "slow viewer screen diverged from fast viewer");
    assert_eq!(ss.colors, sf.colors);
    assert_eq!(ss.last_header.unwrap().is_reverse_video(), sf.last_header.unwrap().is_reverse_video());
    assert_eq!(
        (ss.last_header.unwrap().cursor_col, ss.last_header.unwrap().cursor_row),
        (sf.last_header.unwrap().cursor_col, sf.last_header.unwrap().cursor_row)
    );
}

/// (1.14/1.15) The final screen before `exit`/`closed` is never held by `cells_inflight_window == 0`,
/// `pace_tokens == 0.0`, or unclosed DEC 2026.
#[test]
fn cells_final_screen_flushes_before_exit_even_at_zero_window_and_under_sync() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "cells-exit").unwrap();
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    for cli in [&mut c, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("exit-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; printf 'START\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; printf '\\033[?2026hFINAL_BEFORE_EXIT\\r\\n'; exit 0",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "exiting", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "exiting", "START");

    let _: SubscribeReply =
        c.request(Op::Subscribe(sub_cells_paced("exiting", Role::Watch, None, None, Some(1)))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();

    // Exhaust window (3 -> 0) AND 1 Hz burst tokens (3.0 -> 0.0) without sending FRAME_ACK.
    let (init_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&init_f);
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (fp, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&fp);
        assert!(s.all_text().contains(marker));
    }

    // Let child print under open ?2026h and exit 0 while BOTH window == 0 and tokens == 0.0.
    writeln!(gate_fd, "bye").unwrap();
    gate_fd.flush().unwrap();

    let mut saw_final_before_exit = false;
    let mut saw_exit = false;
    let mut saw_closed = false;
    let until = Instant::now() + Duration::from_secs(10);
    while !saw_closed {
        assert!(Instant::now() < until, "timed out waiting for exit/closed");
        let f = q.next_for(&mut c, h);
        match f.ty {
            ty::CELLS => {
                assert!(!saw_exit, "final CELLS frame must arrive strictly before EVENT exit");
                let cf = decode_cells(&f.payload).unwrap();
                s.apply(&cf);
                if s.all_text().contains("FINAL_BEFORE_EXIT") {
                    assert!(
                        !cf.header.is_sync_active(),
                        "final exit screen must carry SYNC_ACTIVE == 0 even when program exited under ?2026h"
                    );
                    assert!(
                        cf.header.uses_sync(),
                        "final exit screen must carry USES_SYNC == 1 once program opened ?2026h"
                    );
                    saw_final_before_exit = true;
                }
            }
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Exit { code, .. } => {
                    assert_eq!(code, Some(0));
                    saw_exit = true;
                }
                Event::Closed { .. } => {
                    assert!(saw_exit);
                    saw_closed = true;
                }
                _ => {}
            },
            other => panic!("unexpected frame {other:#x}"),
        }
    }
    assert!(saw_final_before_exit, "final screen must flush before exit even at window == 0: {:?}", s.all_text());
}

/// (1.14) Daemon-side `DECSET 2026` (`SYNC_OUTPUT`) hold:
/// - Part A (bound disabled via `G3D_TERMD_TEST_SYNC_HOLD_MS=never`, zero wall-clock race): holds
///   half-drawn frames without consuming window slots until `?2026l`, then delivers ONE complete frame
///   (`SYNC_ACTIVE == 0`).
/// - Part B: a program that forgets `?2026l` is released after the safety bound with
///   `SYNC_ACTIVE == 0` (so downstream clients do not hold it a second time, J1(a)), and further
///   writes while stuck flow immediately on window room without re-entering the hold (T4) until `?2026l`.
#[test]
fn cells_dec2026_holds_half_frame_until_end_and_bounds_stuck_sync() {
    // Part A: normal ?2026h ... ?2026l with timeout bound disabled so slow hosts never race it.
    {
        let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
            cmd.env("G3D_TERMD_TEST_SYNC_HOLD_MS", "never");
        });
        let mut c = Client::connect(&d.socket, "sync-a").unwrap();
        let mut ctrl = Client::connect(&d.socket, "ctrl-a").unwrap();
        for cli in [&mut c, &mut ctrl] {
            cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        }
        let gate = d.dir.join("sync-a.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
        let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

        let script = format!(
            "stty raw -echo; printf 'READY\\r\\n'; \
             read -r _ < '{g}'; \
             printf '\\033[?2026hHALF_PART'; \
             read -r _ < '{g}'; \
             printf '_COMPLETE\\033[?2026l\\r\\n'; \
             exec sleep 100",
            g = gate.display(),
        );
        let cr = create(&mut ctrl, "sa", &["sh", "-c", &script], 40, 6);
        let h = cr.handle;
        wait_capture_contains(&mut ctrl, "sa", "READY");

        let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("sa", Role::Own, None, None))).unwrap();
        let mut q = FrameQueue::new();
        let mut s = MiniScreen::new();
        let (init_f, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&init_f);
        // Replenish window == 1 before the synchronized update begins.
        c.frame_ack(h, 1).unwrap();

        writeln!(gate_fd, "1").unwrap();
        gate_fd.flush().unwrap();
        wait_capture_contains(&mut ctrl, "sa", "HALF_PART");

        // Half-drawn ?2026h frame MUST be held (zero CELLS sent, window slot preserved!).
        let (held, _) = sync_and_drain(&mut c, &mut q, h);
        assert!(held.is_empty(), "half-drawn DEC 2026 frame must not be sent or consume window: {held:?}");

        // Close ?2026l -> complete frame arrives immediately with the preserved window slot!
        writeln!(gate_fd, "2").unwrap();
        gate_fd.flush().unwrap();
        let (complete, _) = next_cells_no_ack(&mut c, &mut q, h);
        assert!(!complete.header.is_sync_active(), "completed frame must have SYNC_ACTIVE == 0");
        assert!(complete.header.uses_sync(), "completed sync frame must set USES_SYNC == 1");
        s.apply(&complete);
        assert!(s.all_text().contains("HALF_PART_COMPLETE"));
    }

    // Part B: stuck ?2026h (no ?2026l) releases at safety bound with SYNC_ACTIVE == 0 (J1(a)),
    // USES_SYNC == 1, and stays released (sticky, T4) for subsequent writes until ?2026l.
    {
        let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
            cmd.env("G3D_TERMD_TEST_SYNC_HOLD_MS", "250");
        });
        let mut c = Client::connect(&d.socket, "sync-b").unwrap();
        let mut ctrl = Client::connect(&d.socket, "ctrl-b").unwrap();
        for cli in [&mut c, &mut ctrl] {
            cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        }
        let gate = d.dir.join("sync-b.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
        let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

        let script = format!(
            "stty raw -echo; printf 'READY\\r\\n'; \
             read -r _ < '{g}'; \
             printf '\\033[?2026hSTUCK_ONE\\r\\n'; \
             read -r _ < '{g}'; \
             printf 'STUCK_TWO\\r\\n'; \
             read -r _ < '{g}'; \
             printf '\\033[?2026lUNSTUCK\\r\\n'; \
             exec sleep 100",
            g = gate.display(),
        );
        let cr = create(&mut ctrl, "sb", &["sh", "-c", &script], 40, 6);
        let h = cr.handle;
        wait_capture_contains(&mut ctrl, "sb", "READY");

        let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("sb", Role::Own, None, None))).unwrap();
        let mut q = FrameQueue::new();
        let mut s = MiniScreen::new();
        let (init_f, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&init_f);
        c.frame_ack(h, 1).unwrap();

        writeln!(gate_fd, "1").unwrap();
        gate_fd.flush().unwrap();
        let (f1, _) = next_cells_no_ack(&mut c, &mut q, h);
        assert!(
            !f1.header.is_sync_active(),
            "frame released at daemon DEC 2026 bound must NOT carry SYNC_ACTIVE (would cause double client hold)"
        );
        assert!(f1.header.uses_sync(), "released stuck sync frame must carry USES_SYNC == 1");
        s.apply(&f1);
        assert!(s.all_text().contains("STUCK_ONE"));

        // T4: Further output while still stuck MUST flow immediately on that read (ahead of an
        // immediate Op::Sync barrier, without re-entering a 250 ms hold), keep SYNC_ACTIVE == 0,
        // and clear USES_SYNC (per-episode: no new ?2026h opened since `f1`).
        c.frame_ack(h, 1).unwrap();
        let (q_before_2, _) = sync_and_drain(&mut c, &mut q, h);
        assert!(q_before_2.is_empty());
        writeln!(gate_fd, "2").unwrap();
        gate_fd.flush().unwrap();
        wait_capture_contains(&mut ctrl, "sb", "STUCK_TWO");
        let (f2_list, _) = sync_and_drain(&mut c, &mut q, h);
        assert!(!f2_list.is_empty(), "released stuck DEC 2026 must stay sticky and flush STUCK_TWO without re-holding");
        for f2 in &f2_list {
            assert!(
                !f2.header.is_sync_active(),
                "subsequent frames during released stuck sync must have SYNC_ACTIVE == 0"
            );
            assert!(
                !f2.header.uses_sync(),
                "subsequent frames in the same released stuck episode must have USES_SYNC == 0"
            );
            s.apply(f2);
        }
        assert!(s.all_text().contains("STUCK_TWO"));

        // Forced repaint while still in the released stuck episode clears both SYNC_ACTIVE and USES_SYNC.
        let _: Empty = c.request(Op::Repaint(RepaintOp { handle: h, history_rows: None })).unwrap();
        let (rep_stuck, _) = next_cells_no_ack(&mut c, &mut q, h);
        assert!(rep_stuck.header.is_full() && !rep_stuck.header.is_sync_active() && !rep_stuck.header.uses_sync());
        s.apply(&rep_stuck);

        // Closing ?2026l ends the episode cleanly with SYNC_ACTIVE == 0 and USES_SYNC == 0.
        c.frame_ack(h, 1).unwrap();
        writeln!(gate_fd, "3").unwrap();
        gate_fd.flush().unwrap();
        let (f3, _) = next_cells_no_ack(&mut c, &mut q, h);
        assert!(!f3.header.is_sync_active() && !f3.header.uses_sync());
        s.apply(&f3);
        assert!(s.all_text().contains("UNSTUCK"));
    }
}

/// (1.14) `Mode::Cells` refuses explicit `flow: "block"` with `bad_request`, always runs
/// latest-wins (`Flow::Lossy`) across `subscribe` and `take`, and a stalled `Role::Own` cells
/// subscriber whose outbound queue overflows well past `--block-high` (via >400 KiB of state
/// events) drops lossily and never pauses PTY reads.
#[test]
fn cells_refuses_block_flow_and_never_pauses_pty_for_stalled_owner() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--block-high",
        "65536",
        "--block-low",
        "16384",
        "--lossy-queue",
        "131072",
    ]);
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    let mut stalled = stalled_client(&d);
    let mut taker = Client::connect(&d.socket, "taker").unwrap();
    for cli in [&mut ctrl, &mut stalled, &mut taker] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("noblock.fifo");
    let done = d.dir.join("noblock-done.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    assert!(std::process::Command::new("mkfifo").arg(&done).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();
    let mut done_fd = std::fs::OpenOptions::new().read(true).write(true).open(&done).unwrap();

    // Emit a distinct title on every line so `stalled` genuinely queues EVENT state frames well
    // past `--block-high 65536` even at window == 0. The daemon sends one for each read of the
    // PTY, and on a busy machine a read takes all it can (4 KiB on Linux, 78 lines), so 20000
    // lines are at least 250 events of about 0.4 KiB: under `Flow::Block` this pauses the PTY and
    // stalls the program; under `Flow::Lossy` it drops lossily and the program finishes immediately.
    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; \
         read -r _ < '{g}'; \
         i=1; while [ $i -le 20000 ]; do \
           printf '\\033]2;noblock_title_%05d_0123456789abcdef\\007L%05d\\r\\n' $i $i; \
           i=$((i+1)); \
         done; \
         printf 'FLOOD_FINISHED\\r\\n'; \
         printf 'done\\n' > '{d}'; \
         exec sleep 100",
        g = gate.display(),
        d = done.display(),
    );
    let cr = create(&mut ctrl, "nb", &["sh", "-c", &script], 80, 24);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "nb", "READY");

    // Explicit flow: Block on Mode::Cells MUST be refused bad_request for every role.
    for role in [Role::Own, Role::Attach, Role::Watch] {
        let err =
            ctrl.request::<SubscribeReply>(Op::Subscribe(sub_cells("nb", role, Some(Flow::Block), None))).unwrap_err();
        assert_eq!(err.code(), Some(code::BAD_REQUEST), "role {role:?}: {err}");
    }

    // Explicit flow: Lossy on Role::Own Mode::Cells MUST be accepted.
    let _: SubscribeReply = taker.request(Op::Subscribe(sub_cells("nb", Role::Own, Some(Flow::Lossy), None))).unwrap();
    let _: Empty = taker.request(Op::Unsubscribe(HandleOnly { handle: h })).unwrap();

    // `taker` subscribes Attach (flow: None) and calls Op::Take -> status MUST stay Flow::Lossy.
    let _: SubscribeReply = taker.request(Op::Subscribe(sub_cells("nb", Role::Attach, None, None))).unwrap();
    let _: TakeReply = taker.request(Op::Take(Take { handle: h, ..Default::default() })).unwrap();
    let st: StatusReply = ctrl.request(Op::Status).unwrap();
    let nb = st.status.terminals.iter().find(|t| t.id == "nb").unwrap();
    assert_eq!(nb.flow, "live");
    assert!(nb.subscribers.iter().all(|sub| sub.flow == Flow::Lossy), "cells owner must stay lossy: {nb:?}");
    let _: Empty = taker.request(Op::Unsubscribe(HandleOnly { handle: h })).unwrap();

    // `stalled` subscribes Role::Own (flow: None), reads initial FULL (leaving window == 0),
    // and STOPS READING its socket.
    let _: SubscribeReply = stalled.request(Op::Subscribe(sub_cells("nb", Role::Own, None, None))).unwrap();
    let mut sq = FrameQueue::new();
    let (init_f, _) = next_cells_no_ack(&mut stalled, &mut sq, h);
    assert!(init_f.header.is_full());

    // Flood state events + lines past --block-high while `stalled` reads nothing:
    // program MUST complete without blocking (poll with 10 s timeout so a reverted Flow::Block
    // fails cleanly instead of hanging forever) and `stalled` must have genuinely hit lossy drop!
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    let mut pfds = [rustix::event::PollFd::new(&done_fd, rustix::event::PollFlags::IN)];
    let ts = rustix::event::Timespec { tv_sec: 10, tv_nsec: 0 };
    assert_eq!(
        rustix::event::poll(&mut pfds, Some(&ts)).unwrap(),
        1,
        "flood behind stalled cells owner blocked PTY (timed out waiting for program completion)"
    );
    use std::io::Read;
    let mut buf = [0u8; 8];
    let n = done_fd.read(&mut buf).unwrap();
    assert!(n > 0);

    // The daemon may still be reading what the program left in the PTY.
    wait_capture_contains(&mut ctrl, "nb", "FLOOD_FINISHED");
    let st2: StatusReply = ctrl.request(Op::Status).unwrap();
    let nb2 = st2.status.terminals.iter().find(|t| t.id == "nb").unwrap();
    assert_eq!(nb2.flow, "live", "stalled cells owner must never block PTY");
    let sub_st = nb2.subscribers.iter().find(|s| s.role == Role::Own).unwrap();
    assert_eq!(sub_st.flow, Flow::Lossy);
    assert!(
        sub_st.queued > 65_536 || sub_st.lagging || sub_st.lags > 0,
        "stalled owner must have genuinely exceeded --block-high 65536 (proving Flow::Block would have paused PTY): {sub_st:?}"
    );
}

/// (1.14) No compatibility mode for `mode: "cells"`: a client announcing `proto < [1, 14]` in
/// `HELLO` is refused `unsupported` (message naming `1.14` and `upgrade`) on `mode: "cells"`,
/// while `mode: "raw"` and `mode: "none"` continue to work on the same connection.
#[test]
fn cells_subscribe_refuses_pre_1_14_client_while_raw_and_none_stay_allowed() {
    use g3d_wire::frame::{self, FrameDecoder};
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    let d = Daemon::start();
    let mut admin = Client::connect(&d.socket, "admin").unwrap();
    admin.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _ = create(&mut admin, "v1", &["sh", "-c", "exec sleep 100"], 40, 8);

    let mut sock = UnixStream::connect(&d.socket).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut dec = FrameDecoder::default();
    let read_one = |s: &mut UnixStream, dec: &mut FrameDecoder| -> Frame {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "unexpected EOF from daemon");
            dec.feed(&buf[..n]);
        }
    };

    // Announce [1, 13].
    sock.write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: [1, 13], client: "old-1.13".into() })).unwrap();
    let wf = read_one(&mut sock, &mut dec);
    assert_eq!(wf.ty, ty::WELCOME);
    let welcome: Welcome = serde_json::from_slice(&wf.payload).unwrap();
    assert_eq!(welcome.proto, PROTO);

    // Subscribe mode: "cells" -> refused `unsupported`, message mentions "1.14" and "upgrade".
    let req_cells = Request { req: 1, op: Op::Subscribe(sub_cells("v1", Role::Watch, None, None)) };
    sock.write_all(&frame::encode_json(ty::REQUEST, 0, &req_cells)).unwrap();
    let rf = read_one(&mut sock, &mut dec);
    assert_eq!(rf.ty, ty::REPLY);
    let err: ReplyErr = serde_json::from_slice(&rf.payload).unwrap();
    assert_eq!(err.req, 1);
    assert_eq!(err.error.code, code::UNSUPPORTED);
    assert!(err.error.message.contains("1.14"), "refusal must name 1.14: {}", err.error.message);
    assert!(
        err.error.message.to_ascii_lowercase().contains("upgrade"),
        "refusal must tell client to upgrade: {}",
        err.error.message
    );

    // Same 1.13 connection can still subscribe in `Mode::Raw` and `Mode::None`!
    let req_raw = Request { req: 2, op: Op::Subscribe(sub_raw("v1", Role::Watch)) };
    sock.write_all(&frame::encode_json(ty::REQUEST, 0, &req_raw)).unwrap();
    let rf2 = read_one(&mut sock, &mut dec);
    assert_eq!(rf2.ty, ty::REPLY);
    let head2: ReplyHead = serde_json::from_slice(&rf2.payload).unwrap();
    assert!(head2.ok && head2.req == 2);
    let sub2: SubscribeReply = serde_json::from_slice(&rf2.payload).unwrap();

    // Unsubscribe and re-subscribe in Mode::None.
    let req_unsub = Request { req: 3, op: Op::Unsubscribe(HandleOnly { handle: sub2.handle }) };
    sock.write_all(&frame::encode_json(ty::REQUEST, 0, &req_unsub)).unwrap();
    loop {
        let f = read_one(&mut sock, &mut dec);
        if f.ty == ty::REPLY {
            let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(head.ok && head.req == 3);
            break;
        }
    }
    let req_none = Request {
        req: 4,
        op: Op::Subscribe(Subscribe {
            id: "v1".into(),
            mode: Mode::None,
            role: Role::Watch,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }),
    };
    sock.write_all(&frame::encode_json(ty::REQUEST, 0, &req_none)).unwrap();
    let rf4 = read_one(&mut sock, &mut dec);
    assert_eq!(rf4.ty, ty::REPLY);
    let head4: ReplyHead = serde_json::from_slice(&rf4.payload).unwrap();
    assert!(head4.ok && head4.req == 4);

    // Zero-downtime daemon-first rollout (1.15/1.16): a client announcing [1, 14] is STILL allowed to
    // subscribe in `Mode::Cells` (minimum cells handshake gate stays [1, 14]).
    let mut sock14 = UnixStream::connect(&d.socket).unwrap();
    sock14.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut dec14 = FrameDecoder::default();
    sock14
        .write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: [1, 14], client: "client-1.14".into() }))
        .unwrap();
    let wf14 = read_one(&mut sock14, &mut dec14);
    assert_eq!(wf14.ty, ty::WELCOME);
    let req_cells14 = Request { req: 1, op: Op::Subscribe(sub_cells("v1", Role::Watch, None, None)) };
    sock14.write_all(&frame::encode_json(ty::REQUEST, 0, &req_cells14)).unwrap();
    let rf14 = read_one(&mut sock14, &mut dec14);
    assert_eq!(rf14.ty, ty::REPLY);
    let head14: ReplyHead = serde_json::from_slice(&rf14.payload).unwrap();
    assert!(head14.ok && head14.req == 1, "1.14 client must still be accepted for mode: cells on 1.16 daemon");
}

/// (1.14) `FRAME_ACK` frame validation and ignore rules:
/// - Valid `FRAME_ACK` on unknown, unsubscribed, `Mode::Raw`, or `Mode::None` handles is silently ignored.
/// - Malformed `FRAME_ACK` payload (length != 2, or `add == 0`) triggers `ERROR bad_frame` and closes.
#[test]
fn cells_frame_ack_validates_payload_and_ignores_non_cells_or_unknown_handles() {
    use g3d_wire::frame;

    let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
    let mut c = Client::connect(&d.socket, "frame-ack-valid").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    let t_raw = create(&mut c, "t-raw", &["sh", "-c", "exec sleep 100"], 40, 8);
    let t_none = create(&mut c, "t-none", &["sh", "-c", "exec sleep 100"], 40, 8);
    let t_unsub = create(&mut c, "t-unsub", &["sh", "-c", "exec sleep 100"], 40, 8);

    let _: SubscribeReply = c.request(Op::Subscribe(sub_raw("t-raw", Role::Watch))).unwrap();
    let _: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "t-none".into(),
            mode: Mode::None,
            role: Role::Watch,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }))
        .unwrap();

    // Valid FRAME_ACK(1) for unknown, unsubscribed, raw, and none handles: all silently ignored.
    for h in [99_999u32, t_unsub.handle, t_raw.handle, t_none.handle] {
        c.frame_ack(h, 1).unwrap();
    }
    let _: Empty = c.request(Op::Ping).unwrap();
    for f in c.take_backlog() {
        if f.ty == ty::EVENT {
            assert!(
                !matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { .. })),
                "ignored FRAME_ACK must never emit EVENT error"
            );
        }
    }

    // Malformed payloads: empty, 1 byte, 3 bytes, and u16::from_le_bytes == 0 -> ERROR bad_frame.
    for bad_payload in [b"".as_slice(), &[1u8], &[1u8, 0, 0], &0u16.to_le_bytes()] {
        let mut bad = Client::connect(&d.socket, "frame-ack-bad").unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        bad.send(&frame::encode(ty::FRAME_ACK, t_raw.handle, bad_payload)).unwrap();
        let err = bad.read_frame().unwrap_err();
        assert_eq!(err.code(), Some(code::BAD_FRAME), "payload {bad_payload:?}: {err}");
    }

    // J3 (1.15): a burst flood of 10,000 FRAME_ACK frames saturates in one atomic counter with zero
    // command backlog, caps `cells_inflight_window` strictly at `W = 3`, stays responsive, and permits
    // exactly 3 screen frames (`ONE`, `TWO`, `THREE`) before pausing `FOUR`.
    let gate = d.dir.join("frame-ack-flood.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();
    let script = format!(
        "stty raw -echo; printf 'INIT\\r\\n'; \
         read -r _ < '{g}'; printf 'ONE\\r\\n'; \
         read -r _ < '{g}'; printf 'TWO\\r\\n'; \
         read -r _ < '{g}'; printf 'THREE\\r\\n'; \
         read -r _ < '{g}'; printf 'FOUR\\r\\n'; \
         exec sleep 100",
        g = gate.display(),
    );
    let t_cells = create(&mut c, "t-cells", &["sh", "-c", &script], 40, 8);
    wait_capture_contains(&mut c, "t-cells", "INIT");
    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("t-cells", Role::Own, None, None))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();
    let (init_f, _) = next_cells_no_ack(&mut c, &mut q, t_cells.handle);
    s.apply(&init_f);

    let mut flood_bytes = Vec::with_capacity(10_000 * 14);
    let one_frame_ack = g3d_wire::encode_frame_ack(t_cells.handle, 1);
    for _ in 0..10_000 {
        flood_bytes.extend_from_slice(&one_frame_ack);
    }
    c.send(&flood_bytes).unwrap();
    clock.advance_ms(500);
    let (quiet_cells, _) = sync_and_drain(&mut c, &mut q, t_cells.handle);
    assert!(quiet_cells.is_empty());

    for marker in ["ONE", "TWO", "THREE"] {
        writeln!(gate_fd, "go").unwrap();
        gate_fd.flush().unwrap();
        let (f, _) = next_cells_no_ack(&mut c, &mut q, t_cells.handle);
        s.apply(&f);
        assert!(s.all_text().contains(marker));
    }

    clock.advance_ms(500);
    writeln!(gate_fd, "4").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut c, "t-cells", "FOUR");
    let (held_four, _) = sync_and_drain(&mut c, &mut q, t_cells.handle);
    assert!(held_four.is_empty(), "10,000 FRAME_ACK frames must saturate at W = 3 so FOUR waits for FRAME_ACK");
}

/// (1.14, T1) Deterministic FIFO-barrier proof that `Owner::run` checks per-subscription `FRAME_ACK`
/// grant flags *between* PTY reads inside its 8-read burst: a `FRAME_ACK(1)` arriving after `step 0`
/// flushes a `CELLS` frame *before* `step 1`'s `read_once` runs (fails red if the mid-burst check
/// is removed).
#[cfg(feature = "test-hooks")]
#[test]
fn cells_frame_ack_flushes_between_pty_reads_mid_burst() {
    struct MidBurstGate {
        entered: std::fs::File,
        hold_path: std::path::PathBuf,
        hold: Option<std::fs::File>,
    }
    impl MidBurstGate {
        fn prepare(dir: &std::path::Path, prefix: &str) -> Self {
            let entered_path = dir.join(format!("{prefix}-entered.fifo"));
            let hold_path = dir.join(format!("{prefix}-hold.fifo"));
            assert!(std::process::Command::new("mkfifo").arg(&entered_path).status().unwrap().success());
            let entered = std::fs::OpenOptions::new().read(true).write(true).open(&entered_path).unwrap();
            Self { entered, hold_path, hold: None }
        }
        fn arm(&mut self) {
            assert!(self.hold.is_none());
            assert!(std::process::Command::new("mkfifo").arg(&self.hold_path).status().unwrap().success());
            let hold = std::fs::OpenOptions::new().read(true).write(true).open(&self.hold_path).unwrap();
            self.hold = Some(hold);
        }
        fn wait_entered(&mut self, secs: u64) {
            use std::io::Read;
            let mut pfds = [rustix::event::PollFd::new(&self.entered, rustix::event::PollFlags::IN)];
            let ts = rustix::event::Timespec { tv_sec: secs as _, tv_nsec: 0 };
            assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "timed out waiting for mid-burst gate");
            let mut mark = [0u8; 2];
            self.entered.read_exact(&mut mark).unwrap();
            assert_eq!(&mark, b"h\n");
        }
        fn disarm(&mut self) {
            let _ = std::fs::remove_file(&self.hold_path);
            self.hold = None;
        }
    }
    impl Drop for MidBurstGate {
        fn drop(&mut self) {
            self.disarm();
        }
    }

    let (d, mut clock) = PaceClock::start_daemon(
        &["--idle-exit", "0"],
        &[
            ("G3D_TERMD_TEST_MID_BURST_BEFORE_ENTERED", "mb-before-entered.fifo"),
            ("G3D_TERMD_TEST_MID_BURST_BEFORE_HOLD", "mb-before-hold.fifo"),
            ("G3D_TERMD_TEST_MID_BURST_AFTER_ENTERED", "mb-after-entered.fifo"),
            ("G3D_TERMD_TEST_MID_BURST_AFTER_HOLD", "mb-after-hold.fifo"),
        ],
    );
    let mut before_gate = MidBurstGate::prepare(&d.dir, "mb-before");
    let mut after_gate = MidBurstGate::prepare(&d.dir, "mb-after");

    let mut c = Client::connect(&d.socket, "midburst-cells").unwrap();
    let mut ctrl = Client::connect(&d.socket, "midburst-ctrl").unwrap();
    for cli in [&mut c, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("mb-prog.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; \
         i=1; while [ $i -le 4000 ]; do printf 'MID_BURST_%05d\\r\\n' $i; i=$((i+1)); done; \
         printf 'MID_BURST_DONE\\r\\n'; exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "mb", &["sh", "-c", &script], 40, 8);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "mb", "READY");

    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("mb", Role::Own, None, None))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();
    // Exhaust W = 3 window (`FULL` + PRE_1 + PRE_2 -> window == 0), then refill tokens via clock
    // so only `cells_inflight_window == 0` holds step 0 until FRAME_ACK(1) arrives mid-burst.
    let (init_f, _) = next_cells_no_ack(&mut c, &mut q, h);
    s.apply(&init_f);
    assert!(s.all_text().contains("READY"));
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (fp, _) = next_cells_no_ack(&mut c, &mut q, h);
        s.apply(&fp);
        assert!(s.all_text().contains(marker));
    }
    clock.advance_ms(500);

    // Arm both mid-burst gates and release the flood: Owner pauses after step 0's read_once.
    before_gate.arm();
    after_gate.arm();
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    before_gate.wait_entered(10);

    // Send FRAME_ACK(1) while Owner is paused between step 0 and step 1, barrier the connection
    // reader with Op::List (served off-owner so it proves cells_frame_acks > 0 before release).
    c.frame_ack(h, 1).unwrap();
    let _: ListReply = c.request(Op::List).unwrap();
    before_gate.disarm();

    // Owner advances to step 1, runs the between-reads ack check, and pauses at after_gate
    // BEFORE step 1's read_once (and BEFORE the post-burst flush).
    after_gate.wait_entered(10);

    // Op::Ping is served on the connection task and queued onto c.out strictly AFTER any CELLS
    // frame queued before after_gate was signaled.
    let _: Empty = c.request(Op::Ping).unwrap();
    let mid_cells: Vec<CellsFrame> = c
        .take_backlog()
        .into_iter()
        .filter(|f| f.stream == h && f.ty == ty::CELLS)
        .map(|f| decode_cells(&f.payload).expect("valid CELLS"))
        .collect();
    after_gate.disarm();

    assert!(
        !mid_cells.is_empty(),
        "FRAME_ACK arriving after step 0 must flush CELLS before step 1's read_once (mid-burst check)"
    );
    for cf in &mid_cells {
        s.apply(cf);
    }
    assert!(s.all_text().contains("MID_BURST_"), "mid-burst frame must carry step-0 output: {:?}", s.all_text());

    // Drain to completion.
    c.frame_ack(h, 1).unwrap();
    let _ = wait_cells_until(&mut c, &mut q, h, &mut s, |s, _, _| {
        clock.advance_ms(500); // a pace token for each frame
        s.all_text().contains("MID_BURST_DONE")
    });
}

/// (1.14) Under a continuous flood, `Owner::run` polls per-subscription `FRAME_ACK` grant flags
/// between PTY reads so incoming grants flush promptly and the screen converges cleanly at the
/// end of the flood.
#[test]
fn cells_frame_ack_progresses_under_continuous_flood_and_converges() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "flood-viewer").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let script = "stty raw -echo; \
         i=1; while [ $i -le 15000 ]; do \
           printf 'FLOOD_%06d_0123456789abcdef0123456789abcdef\\r\\n' $i; \
           i=$((i+1)); \
         done; \
         printf 'FLOOD_END_MARKER\\r\\n'; \
         exec sleep 100";
    let cr = create(&mut c, "flood", &["sh", "-c", script], 80, 24);
    let h = cr.handle;

    let _: SubscribeReply = c.request(Op::Subscribe(sub_cells("flood", Role::Own, None, None))).unwrap();
    let mut q = FrameQueue::new();
    let mut s = MiniScreen::new();
    let (frames, _) = wait_cells_until(&mut c, &mut q, h, &mut s, |s, _, _| s.all_text().contains("FLOOD_END_MARKER"));
    assert!(!frames.is_empty());
    assert!(s.all_text().contains("FLOOD_END_MARKER"));
}

/// (1.14) Multiple subscribers with DIFFERENT baselines served by ONE `Owner::flush_cells` call:
/// - Part A (`flush_cells(false)`): a `DECSET 2026` hold ends while `fast` (baseline B1), `slow`
///   (baseline B0), and `twin` (baseline B0, same as `slow`) all hold window 1 simultaneously; each
///   must be encoded against its OWN baseline (distinct scroll deltas `-1` vs `-2` and row edits).
/// - Part B (`flush_cells(true)`): terminal exits while `fast` (baseline B3) and `slow`/`twin`
///   (baseline B2) are all at window 0; the single forced final flush must converge all three
///   bit-exact before `EVENT exit`.
#[test]
fn cells_single_flush_encodes_distinct_baselines_per_subscriber() {
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, dir| {
        cmd.env("G3D_TERMD_TEST_SYNC_HOLD_MS", "never");
        cmd.env(PaceClock::ENV, dir.join(PaceClock::FILE));
    });
    let mut clock = PaceClock { path: d.dir.join(PaceClock::FILE), offset_ms: 0 };
    clock.write(0);
    let mut fast = Client::connect(&d.socket, "same-flush-fast").unwrap();
    let mut slow = Client::connect(&d.socket, "same-flush-slow").unwrap();
    let mut twin = Client::connect(&d.socket, "same-flush-twin").unwrap();
    let mut ctrl = Client::connect(&d.socket, "same-flush-ctrl").unwrap();
    for cli in [&mut fast, &mut slow, &mut twin, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("same-flush.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         printf 'R0\\r\\nR1\\r\\nR2\\r\\nR3\\r\\nR4\\r\\nR5'; \
         read -r _ < '{g}'; printf '\\033[1;1HR0'; \
         read -r _ < '{g}'; printf '\\033[2;1HR1'; \
         read -r _ < '{g}'; \
         printf '\\033[4;1HR3_EDITED\\033[6;1HR5\\r\\nR6'; \
         read -r _ < '{g}'; \
         printf '\\033[?2026h\\033[4;1HR4_SYNC'; \
         read -r _ < '{g}'; \
         printf '\\033[6;1HR6\\r\\nR7\\033[?2026l'; \
         read -r _ < '{g}'; \
         printf '\\033[3;1HR4_PRE_EXIT\\033[6;1HR7\\r\\nR8'; \
         read -r _ < '{g}'; \
         printf '\\033[6;1HR8\\r\\nEXIT_ROW'; \
         exit 0",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "sameflush", &["sh", "-c", &script], 24, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "sameflush", "R5");

    // Subscribe fast (index 0), slow (index 1), twin (index 2).
    let _: SubscribeReply = fast.request(Op::Subscribe(sub_cells("sameflush", Role::Own, None, None))).unwrap();
    let _: SubscribeReply = slow.request(Op::Subscribe(sub_cells("sameflush", Role::Watch, None, None))).unwrap();
    let _: SubscribeReply = twin.request(Op::Subscribe(sub_cells("sameflush", Role::Watch, None, None))).unwrap();

    let mut qf = FrameQueue::new();
    let mut qs = FrameQueue::new();
    let mut qt = FrameQueue::new();
    let mut sf = MiniScreen::new();
    let mut ss = MiniScreen::new();
    let mut st = MiniScreen::new();

    // All three receive initial FULL (baseline B0, window 3 -> 2), then 2 cursor moves bring all
    // three to `window == 0` cleanly.
    let (fi, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    let (si, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    let (ti, _) = next_cells_no_ack(&mut twin, &mut qt, h);
    sf.apply(&fi);
    ss.apply(&si);
    st.apply(&ti);
    for _ in 0..2 {
        writeln!(gate_fd, "pre").unwrap();
        gate_fd.flush().unwrap();
        sf.apply(&next_cells_no_ack(&mut fast, &mut qf, h).0);
        ss.apply(&next_cells_no_ack(&mut slow, &mut qs, h).0);
        st.apply(&next_cells_no_ack(&mut twin, &mut qt, h).0);
    }
    clock.advance_ms(500);
    assert_eq!(sf.all_text(), ss.all_text());
    assert_eq!(ss.all_text(), st.all_text());

    // Stage 1: only `fast` has window room -> advances to baseline B1 (`R3_EDITED` + scroll 1 -> `R6`),
    // while `slow` and `twin` remain at baseline B0 and window 0. Wait for bash's line-buffered
    // `printf` (`...\r\n` then `R6`) to finish reaching the emulator before opening `fast`'s window.
    writeln!(gate_fd, "1").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "sameflush", "R6");
    fast.frame_ack(h, 1).unwrap();
    let (f1, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    sf.apply(&f1);
    assert_eq!(sf.row_text(2), "R3_EDITED");
    assert_eq!(sf.row_text(5), "R6");
    let (s_held, _) = sync_and_drain(&mut slow, &mut qs, h);
    let (t_held, _) = sync_and_drain(&mut twin, &mut qt, h);
    assert!(s_held.is_empty() && t_held.is_empty());

    // Stage 2: enter DECSET 2026 (`?2026h`) and edit row 3 (`R4_SYNC`). Once daemon holds the
    // update, ack ALL THREE subscribers and barrier on Op::Sync so all three hold window == 1
    // simultaneously with distinct baselines (fast=B1, slow=B0, twin=B0).
    writeln!(gate_fd, "2").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "sameflush", "R4_SYNC");

    fast.frame_ack(h, 1).unwrap();
    slow.frame_ack(h, 1).unwrap();
    twin.frame_ack(h, 1).unwrap();
    let (fh, _) = sync_and_drain(&mut fast, &mut qf, h);
    let (sh, _) = sync_and_drain(&mut slow, &mut qs, h);
    let (th, _) = sync_and_drain(&mut twin, &mut qt, h);
    assert!(fh.is_empty() && sh.is_empty() && th.is_empty(), "all three must still be held under DECSET 2026");

    // Stage 3: end DECSET 2026 (`?2026l`) after one more scroll (`R7`). A SINGLE `flush_cells(false)`
    // serves all three subscribers: `fast` needs scroll delta -1, `slow` and `twin` need delta -2
    // plus `R3_EDITED` and `R6`.
    writeln!(gate_fd, "3").unwrap();
    gate_fd.flush().unwrap();

    let (f_rel, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    let (s_rel, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    let (t_rel, _) = next_cells_no_ack(&mut twin, &mut qt, h);
    assert!(!f_rel.header.is_full() && !s_rel.header.is_full() && !t_rel.header.is_full());
    assert_eq!(f_rel.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
    assert_eq!(s_rel.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));
    assert_eq!(t_rel.scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));
    sf.apply(&f_rel);
    ss.apply(&s_rel);
    st.apply(&t_rel);

    let want_stage3 = "R2\nR3_EDITED\nR4_SYNC\nR5\nR6\nR7";
    assert_eq!(sf.all_text(), want_stage3, "fast screen mismatch after single-flush DEC 2026 release");
    assert_eq!(ss.all_text(), want_stage3, "slow screen diverged from fast in single-flush DEC 2026 release");
    assert_eq!(st.all_text(), want_stage3, "twin screen diverged from fast in single-flush DEC 2026 release");

    // Part B: diverge `fast` to baseline B3 while `slow`/`twin` stay at baseline B2 (all window 0),
    // then exit so a SINGLE `flush_cells(true)` serves all three with distinct baselines.
    writeln!(gate_fd, "4").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "sameflush", "R8");
    fast.frame_ack(h, 1).unwrap();
    let (f4, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    sf.apply(&f4);
    assert_eq!(sf.row_text(1), "R4_PRE_EXIT");
    assert_eq!(sf.row_text(5), "R8");
    let (s_held2, _) = sync_and_drain(&mut slow, &mut qs, h);
    let (t_held2, _) = sync_and_drain(&mut twin, &mut qt, h);
    assert!(s_held2.is_empty() && t_held2.is_empty());

    writeln!(gate_fd, "5").unwrap();
    gate_fd.flush().unwrap();

    let drain_to_exit = |cli: &mut Client, q: &mut FrameQueue, screen: &mut MiniScreen| -> Vec<CellsFrame> {
        let mut frames = Vec::new();
        let mut saw_exit = false;
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < until, "timed out waiting for exit/closed");
            let f = q.next_for(cli, h);
            match f.ty {
                ty::CELLS => {
                    assert!(!saw_exit, "final CELLS must precede EVENT exit");
                    let cf = decode_cells(&f.payload).unwrap();
                    screen.apply(&cf);
                    frames.push(cf);
                }
                ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                    Event::Exit { code, .. } => {
                        assert_eq!(code, Some(0));
                        saw_exit = true;
                    }
                    Event::Closed { .. } => {
                        assert!(saw_exit);
                        return frames;
                    }
                    _ => {}
                },
                other => panic!("unexpected frame {other:#x}"),
            }
        }
    };

    let f_exit = drain_to_exit(&mut fast, &mut qf, &mut sf);
    let s_exit = drain_to_exit(&mut slow, &mut qs, &mut ss);
    let t_exit = drain_to_exit(&mut twin, &mut qt, &mut st);
    assert_eq!(f_exit.len(), 1);
    assert_eq!(s_exit.len(), 1);
    assert_eq!(t_exit.len(), 1);
    assert_eq!(f_exit[0].scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -1 }));
    assert_eq!(s_exit[0].scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));
    assert_eq!(t_exit[0].scroll, Some(ScrollShift { top: 0, bottom: 6, delta: -2 }));

    let want_exit = "R4_PRE_EXIT\nR5\nR6\nR7\nR8\nEXIT_ROW";
    assert_eq!(sf.all_text(), want_exit);
    assert_eq!(ss.all_text(), want_exit, "slow screen diverged from fast in single-flush exit");
    assert_eq!(st.all_text(), want_exit, "twin screen diverged from fast in single-flush exit");
}

/// Deterministic FIFO harness for `Owner::run` command-batch tests (R1 / N1): holds `Owner`
/// inside an in-flight command (`G3D_TERMD_TEST_PRE_PUBLISH_*`) and confirms a concurrent
/// `Op::Subscribe` has been enqueued into `Owner.rx` (`G3D_TERMD_TEST_SUBSCRIBE_QUEUED_FILE`)
/// before disarming the hold.
#[cfg(feature = "test-hooks")]
struct BatchHoldHarness {
    entered: std::fs::File,
    hold_path: std::path::PathBuf,
    hold: Option<std::fs::File>,
    sub_queued_path: std::path::PathBuf,
    sub_queued: Option<std::fs::File>,
}

#[cfg(feature = "test-hooks")]
impl BatchHoldHarness {
    fn prepare(dir: &std::path::Path, prefix: &str) -> Self {
        let entered_path = dir.join(format!("{prefix}-entered.fifo"));
        let hold_path = dir.join(format!("{prefix}-hold.fifo"));
        let sub_queued_path = dir.join(format!("{prefix}-sub-queued.fifo"));
        assert!(std::process::Command::new("mkfifo").arg(&entered_path).status().unwrap().success());
        let entered = std::fs::OpenOptions::new().read(true).write(true).open(&entered_path).unwrap();
        Self { entered, hold_path, hold: None, sub_queued_path, sub_queued: None }
    }

    fn arm_hold(&mut self) {
        assert!(self.hold.is_none());
        assert!(std::process::Command::new("mkfifo").arg(&self.hold_path).status().unwrap().success());
        let hold = std::fs::OpenOptions::new().read(true).write(true).open(&self.hold_path).unwrap();
        self.hold = Some(hold);
    }

    fn wait_entered(&mut self, secs: u64) {
        use std::io::Read;
        let mut pfds = [rustix::event::PollFd::new(&self.entered, rustix::event::PollFlags::IN)];
        let ts = rustix::event::Timespec { tv_sec: secs as _, tv_nsec: 0 };
        assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "timed out waiting for pre-publish hold");
        let mut mark = [0u8; 2];
        self.entered.read_exact(&mut mark).unwrap();
        assert_eq!(&mark, b"h\n");
    }

    fn disarm_hold(&mut self) {
        let _ = std::fs::remove_file(&self.hold_path);
        self.hold = None;
    }

    fn arm_sub_queued(&mut self) {
        assert!(self.sub_queued.is_none());
        assert!(std::process::Command::new("mkfifo").arg(&self.sub_queued_path).status().unwrap().success());
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&self.sub_queued_path).unwrap();
        self.sub_queued = Some(f);
    }

    fn wait_sub_queued(&mut self, secs: u64) {
        use std::io::Read;
        let f = self.sub_queued.as_mut().expect("arm_sub_queued first");
        let mut pfds = [rustix::event::PollFd::new(&*f, rustix::event::PollFlags::IN)];
        let ts = rustix::event::Timespec { tv_sec: secs as _, tv_nsec: 0 };
        assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "timed out waiting for Subscribe enqueue");
        let mut mark = [0u8; 2];
        f.read_exact(&mut mark).unwrap();
        assert_eq!(&mark, b"s\n");
    }

    fn disarm_sub_queued(&mut self) {
        let _ = std::fs::remove_file(&self.sub_queued_path);
        self.sub_queued = None;
    }
}

#[cfg(feature = "test-hooks")]
impl Drop for BatchHoldHarness {
    fn drop(&mut self) {
        self.disarm_hold();
        self.disarm_sub_queued();
    }
}

/// (1.14, R1, T-a) Deterministic proof that a `FRAME_ACK` grant arriving while `Owner` is handling
/// an earlier command and before an excluded command (`Subscribe` without resize) in the same
/// command batch is NOT swallowed: `Owner` flushes the acked viewer once the batch ends so an
/// idle shown terminal never keeps a stale screen.
#[cfg(feature = "test-hooks")]
#[test]
fn cells_frame_ack_absorbed_before_excluded_command_still_flushes() {
    let (d, mut clock) = PaceClock::start_daemon(
        &["--idle-exit", "0"],
        &[
            ("G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE", "r1-entered.fifo"),
            ("G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE", "r1-hold.fifo"),
            ("G3D_TERMD_TEST_SUBSCRIBE_QUEUED_FILE", "r1-sub-queued.fifo"),
        ],
    );
    let mut harness = BatchHoldHarness::prepare(&d.dir, "r1");

    let mut viewer_a = Client::connect(&d.socket, "r1-viewer-a").unwrap();
    let mut viewer_b = Client::connect(&d.socket, "r1-viewer-b").unwrap();
    let mut ctrl = Client::connect(&d.socket, "r1-ctrl").unwrap();
    for cli in [&mut viewer_a, &mut viewer_b, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: Empty = viewer_b.request(Op::Ping).unwrap();

    let gate = d.dir.join("r1-prog.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; printf 'FIRST_FRAME\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; printf 'HELD_LAST\\r\\n'; exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "r1", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "r1", "FIRST_FRAME");

    let _: SubscribeReply = viewer_a.request(Op::Subscribe(sub_cells("r1", Role::Own, None, None))).unwrap();
    let mut qa = FrameQueue::new();
    let mut sa = MiniScreen::new();
    let (init_f, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
    sa.apply(&init_f);
    assert!(sa.all_text().contains("FIRST_FRAME"));
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (fp, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
        sa.apply(&fp);
        assert!(sa.all_text().contains(marker));
    }
    clock.advance_ms(500);

    // Program prints HELD_LAST and goes completely idle while viewer A has window == 0.
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "r1", "HELD_LAST");
    let (held_a, _) = sync_and_drain(&mut viewer_a, &mut qa, h);
    assert!(held_a.is_empty());

    // 1. Park Owner inside ctrl's Capture (in Owner::handle right before publish_subs).
    harness.arm_hold();
    let cap_thread = std::thread::spawn(move || {
        let _: CaptureReply = ctrl
            .request(Op::Capture(Capture { id: "r1".into(), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        ctrl
    });
    harness.wait_entered(10);

    // 2. While Owner is parked: deterministically enqueue viewer B's excluded Subscribe into
    //    Owner.rx (confirmed via G3D_TERMD_TEST_SUBSCRIBE_QUEUED_FILE) AND set viewer A's FRAME_ACK
    //    grant flag (confirmed via viewer A's off-owner Op::List barrier).
    harness.arm_sub_queued();
    let sub_thread = std::thread::spawn(move || {
        let _: SubscribeReply = viewer_b.request(Op::Subscribe(sub_cells("r1", Role::Watch, None, None))).unwrap();
        viewer_b
    });
    harness.wait_sub_queued(10);
    harness.disarm_sub_queued();
    viewer_a.frame_ack(h, 1).unwrap();
    let _: ListReply = viewer_a.request(Op::List).unwrap();

    // 3. Disarm the hold: Owner pops Subscribe(B), drains A's grant, skips pre-flush, handles
    //    Subscribe(B), and flushes A at the end of the command batch.
    harness.disarm_hold();
    let _ctrl = cap_thread.join().unwrap();
    let _viewer_b = sub_thread.join().unwrap();

    // 4. Barrier A with Op::Sync: A MUST already have received HELD_LAST (not left stale!).
    let (flushed_a, _) = sync_and_drain(&mut viewer_a, &mut qa, h);
    assert!(
        !flushed_a.is_empty(),
        "R1: viewer A's FRAME_ACK absorbed before excluded Subscribe(B) must not be swallowed"
    );
    for cf in &flushed_a {
        sa.apply(cf);
    }
    assert!(sa.all_text().contains("HELD_LAST"), "viewer A missed HELD_LAST: {:?}", sa.all_text());
}

/// (1.14, N1) Deterministic proof that a `FRAME_ACK` grant arriving before a resizing excluded
/// command (`Subscribe` with `Role::Own` and new cols/rows) is drained *before* that command so
/// its forced `FULL` consumes the ack instead of leaving `cells_inflight_window > 0` for a second
/// unpaced frame.
#[cfg(feature = "test-hooks")]
#[test]
fn cells_frame_ack_before_resizing_excluded_command_is_consumed_by_full() {
    let (d, mut clock) = PaceClock::start_daemon(
        &["--idle-exit", "0"],
        &[
            ("G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE", "n1-entered.fifo"),
            ("G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE", "n1-hold.fifo"),
            ("G3D_TERMD_TEST_SUBSCRIBE_QUEUED_FILE", "n1-sub-queued.fifo"),
        ],
    );
    let mut harness = BatchHoldHarness::prepare(&d.dir, "n1");

    let mut viewer_a = Client::connect(&d.socket, "n1-viewer-a").unwrap();
    let mut viewer_b = Client::connect(&d.socket, "n1-viewer-b").unwrap();
    let mut ctrl = Client::connect(&d.socket, "n1-ctrl").unwrap();
    for cli in [&mut viewer_a, &mut viewer_b, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: Empty = viewer_b.request(Op::Ping).unwrap();

    let gate = d.dir.join("n1-prog.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; printf 'INIT_N1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; printf 'AFTER_RESIZE_N1\\r\\n'; exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "n1", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "n1", "INIT_N1");

    // Viewer A subscribes as Watch at 40x6; exhaust W = 3 window (`FULL` + PRE_1 + PRE_2 -> window == 0)
    // and refill pace tokens so only `cells_inflight_window` gates `AFTER_RESIZE_N1`.
    let _: SubscribeReply = viewer_a.request(Op::Subscribe(sub_cells("n1", Role::Watch, None, None))).unwrap();
    let mut qa = FrameQueue::new();
    let mut sa = MiniScreen::new();
    let (init_f, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
    assert_eq!((init_f.header.cols, init_f.header.rows), (40, 6));
    sa.apply(&init_f);
    assert!(sa.all_text().contains("INIT_N1"));
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (fp, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
        sa.apply(&fp);
        assert!(sa.all_text().contains(marker));
    }
    clock.advance_ms(500);

    // 1. Park Owner inside ctrl's Capture.
    harness.arm_hold();
    let cap_thread = std::thread::spawn(move || {
        let _: CaptureReply = ctrl
            .request(Op::Capture(Capture { id: "n1".into(), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        ctrl
    });
    harness.wait_entered(10);

    // 2. While Owner is parked: deterministically enqueue viewer B's owner Subscribe(50x10)
    //    (an excluded command that resizes and sends a forced FULL to viewer A) AND set viewer A's
    //    FRAME_ACK grant flag.
    harness.arm_sub_queued();
    let sub_thread = std::thread::spawn(move || {
        let mut sub = sub_cells("n1", Role::Own, None, None);
        sub.cols = Some(50);
        sub.rows = Some(10);
        let _: SubscribeReply = viewer_b.request(Op::Subscribe(sub)).unwrap();
        viewer_b
    });
    harness.wait_sub_queued(10);
    harness.disarm_sub_queued();
    viewer_a.frame_ack(h, 1).unwrap();
    let _: ListReply = viewer_a.request(Op::List).unwrap();

    // 3. Disarm the hold: Owner drains A's grant BEFORE running Subscribe(B, 50x10), so the forced
    //    50x10 FULL consumes A's ack (leaving window == 0, NOT 1).
    harness.disarm_hold();
    let mut ctrl = cap_thread.join().unwrap();
    let _viewer_b = sub_thread.join().unwrap();

    let (resized_f, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
    assert!(resized_f.header.is_full(), "resizing Subscribe(B) must deliver a forced FULL to A");
    assert_eq!((resized_f.header.cols, resized_f.header.rows), (50, 10));
    sa.apply(&resized_f);

    // 4. Program now prints AFTER_RESIZE_N1. Because viewer A has NOT sent FRAME_ACK since the
    //    50x10 forced FULL, viewer A MUST NOT receive an unpaced frame!
    writeln!(gate_fd, "go").unwrap();
    gate_fd.flush().unwrap();
    wait_capture_contains(&mut ctrl, "n1", "AFTER_RESIZE_N1");
    let (leaked, _) = sync_and_drain(&mut viewer_a, &mut qa, h);
    assert!(
        leaked.is_empty(),
        "N1: FRAME_ACK arriving before resizing Subscribe(B) must be consumed by the forced FULL, not leak a second frame ({} leaked)",
        leaked.len()
    );

    // 5. Sending FRAME_ACK now delivers AFTER_RESIZE_N1.
    viewer_a.frame_ack(h, 1).unwrap();
    let (after_f, _) = next_cells_no_ack(&mut viewer_a, &mut qa, h);
    sa.apply(&after_f);
    assert!(sa.all_text().contains("AFTER_RESIZE_N1"));
}

/// (1.14) Per-episode, per-subscriber `cells_flags::USES_SYNC`:
/// - `false` before the terminal's program opens `DECSET 2026` (and C1 `?2026h` inside an OSC
///   title does not spoof it).
/// - Set (`true`) on a subscriber's live frame after a `DECSET 2026` open (including a complete
///   single-chunk `?2026h...?2026l`, where `SYNC_ACTIVE == 0`).
/// - Clears (`false`) on subsequent plain deltas, `Op::Repaint` `FULL`, `Op::View` (`FULL | VIEW`),
///   and `Op::View { live: true }` `FULL` with no new `?2026h` (so a client clear-hold timeout
///   backoff is never re-latched).
/// - Tracked per subscriber: a slow viewer that missed an episode still receives `USES_SYNC == 1`
///   when it catches up (both via `flush_cells` and via a shared forced `Resize` `FULL` alongside
///   a fast viewer that already received `USES_SYNC == 0`).
/// - Re-sets (`true`) on a subsequent `?2026h` episode and clears (`false`) again afterward.
/// - A late subscriber joining after at least one `?2026h` gets `USES_SYNC == 1` on its initial
///   `FULL` and `USES_SYNC == 0` on its next plain frame.
#[test]
fn cells_uses_sync_flag_is_per_episode_and_per_subscriber() {
    let (d, mut clock) = PaceClock::start_daemon(&["--idle-exit", "0"], &[]);
    let mut fast = Client::connect(&d.socket, "uses-sync-fast").unwrap();
    let mut slow = Client::connect(&d.socket, "uses-sync-slow").unwrap();
    let mut late = Client::connect(&d.socket, "uses-sync-late").unwrap();
    let mut ctrl = Client::connect(&d.socket, "uses-sync-ctrl").unwrap();
    for cli in [&mut fast, &mut slow, &mut late, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate = d.dir.join("uses-sync.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    let script = format!(
        "stty raw -echo; \
         i=1; while [ $i -le 10 ]; do printf 'HIST_%02d\\r\\n' $i; i=$((i+1)); done; \
         printf 'PLAIN_INIT\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_1\\r\\n'; \
         read -r _ < '{g}'; printf 'PRE_2\\r\\n'; \
         read -r _ < '{g}'; \
         printf '\\033]2;fake_\\233?2026h_title\\007PLAIN_OSC\\r\\n'; \
         read -r _ < '{g}'; \
         printf '\\033[?2026hSYNC_EP1\\033[?2026l\\r\\n'; \
         read -r _ < '{g}'; \
         printf 'PLAIN_AFTER_EP1\\r\\n'; \
         read -r _ < '{g}'; \
         printf 'PLAIN_FOR_SLOW\\r\\n'; \
         read -r _ < '{g}'; \
         printf '\\033[?2026hSYNC_EP2\\033[?2026l\\r\\n'; \
         read -r _ < '{g}'; \
         printf 'PLAIN_AFTER_EP2\\r\\n'; \
         read -r _ < '{g}'; \
         printf 'PLAIN_FOR_LATE\\r\\n'; \
         exec sleep 100",
        g = gate.display(),
    );
    let cr = create(&mut ctrl, "usync", &["sh", "-c", &script], 40, 6);
    let h = cr.handle;
    wait_capture_contains(&mut ctrl, "usync", "PLAIN_INIT");

    let _: SubscribeReply = fast.request(Op::Subscribe(sub_cells("usync", Role::Own, None, None))).unwrap();
    let _: SubscribeReply = slow.request(Op::Subscribe(sub_cells("usync", Role::Watch, None, None))).unwrap();
    let mut qf = FrameQueue::new();
    let mut qs = FrameQueue::new();
    let mut sf = MiniScreen::new();
    let mut ss = MiniScreen::new();

    // 1. Before any DECSET 2026: both initial FULLs have USES_SYNC == 0. Exhaust both windows to 0
    //    via PRE_1 & PRE_2 so slow is genuinely held at `cells_inflight_window == 0` across Episode 1.
    let (init_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    let (init_s, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    assert!(init_f.header.is_full() && !init_f.header.uses_sync());
    assert!(init_s.header.is_full() && !init_s.header.uses_sync());
    sf.apply(&init_f);
    ss.apply(&init_s);
    for marker in ["PRE_1", "PRE_2"] {
        writeln!(gate_fd, "p").unwrap();
        gate_fd.flush().unwrap();
        let (ff, _) = next_cells_no_ack(&mut fast, &mut qf, h);
        let (fs, _) = next_cells_no_ack(&mut slow, &mut qs, h);
        assert!(!ff.header.uses_sync() && !fs.header.uses_sync());
        sf.apply(&ff);
        ss.apply(&fs);
        assert!(sf.all_text().contains(marker));
    }
    clock.advance_ms(500);

    // 2. C1 CSI `?2026h` inside an OSC title must NOT spoof USES_SYNC.
    fast.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "1").unwrap();
    gate_fd.flush().unwrap();
    let (osc_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(!osc_f.header.uses_sync(), "OSC string containing C1 ?2026h must not set USES_SYNC");
    sf.apply(&osc_f);
    assert!(sf.all_text().contains("PLAIN_OSC"));

    // 3. Episode 1 (`?2026h SYNC_EP1 ?2026l`): fast sees SYNC_ACTIVE == 0, USES_SYNC == 1.
    //    (slow stays at window == 0, keeping its sync epoch behind.)
    fast.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "2").unwrap();
    gate_fd.flush().unwrap();
    let (ep1_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(!ep1_f.header.is_sync_active(), "closed single-chunk update must have SYNC_ACTIVE == 0");
    assert!(ep1_f.header.uses_sync(), "Episode 1 must set USES_SYNC == 1 on fast's frame");
    sf.apply(&ep1_f);
    assert!(sf.all_text().contains("SYNC_EP1"));

    // 4. Subsequent plain output, Repaint, scrollback View, and return-to-live View on fast MUST
    //    all carry USES_SYNC == 0 (never re-latch a backed-off client).
    fast.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "3").unwrap();
    gate_fd.flush().unwrap();
    let (plain1_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(!plain1_f.header.is_sync_active());
    assert!(!plain1_f.header.uses_sync(), "plain delta after Episode 1 must have USES_SYNC == 0");
    sf.apply(&plain1_f);
    assert!(sf.all_text().contains("PLAIN_AFTER_EP1"));

    let _: Empty = fast.request(Op::Repaint(RepaintOp { handle: h, history_rows: None })).unwrap();
    let (rep_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(
        rep_f.header.is_full() && !rep_f.header.uses_sync(),
        "Repaint with no new episode must have USES_SYNC == 0"
    );
    sf.apply(&rep_f);

    let vr: ViewReply = fast.request(Op::View(View { handle: h, delta: Some(4), live: None })).unwrap();
    assert!(vr.offset > 0);
    let (view_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(
        view_f.header.is_full() && view_f.header.is_view() && !view_f.header.uses_sync(),
        "scrollback FULL|VIEW must always have USES_SYNC == 0"
    );

    let vr_live: ViewReply = fast.request(Op::View(View { handle: h, delta: None, live: Some(true) })).unwrap();
    assert_eq!(vr_live.offset, 0);
    let (live_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(
        live_f.header.is_full() && !live_f.header.is_view() && !live_f.header.uses_sync(),
        "return-to-live FULL with no new episode must have USES_SYNC == 0"
    );
    sf.apply(&live_f);

    // 5. Now slow catches up across Episode 1: slow STILL gets USES_SYNC == 1 because Episode 1
    //    opened since slow's last frame (per-subscriber independence!).
    slow.frame_ack(h, 1).unwrap();
    let (catchup_s, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    assert!(catchup_s.header.uses_sync(), "slow viewer catching up past Episode 1 must still receive USES_SYNC == 1");
    ss.apply(&catchup_s);
    assert!(ss.all_text().contains("PLAIN_AFTER_EP1"));

    // Next plain frame delivered to both fast and slow carries USES_SYNC == 0 for both.
    clock.advance_ms(500);
    fast.frame_ack(h, 1).unwrap();
    slow.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "4").unwrap();
    gate_fd.flush().unwrap();
    let (p4_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    let (p4_s, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    assert!(!p4_f.header.uses_sync() && !p4_s.header.uses_sync());
    sf.apply(&p4_f);
    ss.apply(&p4_s);
    assert!(ss.all_text().contains("PLAIN_FOR_SLOW"));

    // 6. Episode 2 (`?2026h SYNC_EP2 ?2026l`): fast gets USES_SYNC == 1 again while slow stays at
    //    window 0. Then fast resizes the terminal so push_live_cells_full_indices serves BOTH in
    //    one call: fast gets USES_SYNC == 0 (already saw Episode 2), slow gets USES_SYNC == 1!
    fast.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "5").unwrap();
    gate_fd.flush().unwrap();
    let (ep2_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(!ep2_f.header.is_sync_active());
    assert!(ep2_f.header.uses_sync(), "Episode 2 must re-set USES_SYNC == 1 on fast");
    sf.apply(&ep2_f);
    assert!(sf.all_text().contains("SYNC_EP2"));

    let _: Empty = fast.request(Op::Resize(Resize { handle: h, cols: 44, rows: 6 })).unwrap();
    let (rsz_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    let (rsz_s, _) = next_cells_no_ack(&mut slow, &mut qs, h);
    assert!(
        rsz_f.header.is_full() && !rsz_f.header.uses_sync(),
        "fast already saw Episode 2 -> Resize FULL USES_SYNC == 0"
    );
    assert!(rsz_s.header.is_full() && rsz_s.header.uses_sync(), "slow missed Episode 2 -> Resize FULL USES_SYNC == 1");
    sf.apply(&rsz_f);
    ss.apply(&rsz_s);

    // Subsequent plain output after Episode 2 clears USES_SYNC back to 0.
    clock.advance_ms(500);
    fast.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "6").unwrap();
    gate_fd.flush().unwrap();
    let (plain2_f, _) = next_cells_no_ack(&mut fast, &mut qf, h);
    assert!(!plain2_f.header.uses_sync(), "plain delta after Episode 2 must have USES_SYNC == 0");
    sf.apply(&plain2_f);
    assert!(sf.all_text().contains("PLAIN_AFTER_EP2"));

    // 7. A late subscriber joining after Episode 2 gets USES_SYNC == 1 on its initial FULL (so a
    //    new viewer knows the running program uses sync), and USES_SYNC == 0 on its next plain frame.
    let _: SubscribeReply = late.request(Op::Subscribe(sub_cells("usync", Role::Watch, None, None))).unwrap();
    let mut ql = FrameQueue::new();
    let mut sl = MiniScreen::new();
    let (late_init, _) = next_cells_no_ack(&mut late, &mut ql, h);
    assert!(late_init.header.is_full());
    assert!(late_init.header.uses_sync(), "late subscriber must receive USES_SYNC == 1 on initial FULL");
    sl.apply(&late_init);

    late.frame_ack(h, 1).unwrap();
    writeln!(gate_fd, "7").unwrap();
    gate_fd.flush().unwrap();
    let (late_plain, _) = next_cells_no_ack(&mut late, &mut ql, h);
    assert!(!late_plain.header.uses_sync(), "late subscriber's subsequent plain frame must have USES_SYNC == 0");
    sl.apply(&late_plain);
    assert!(sl.all_text().contains("PLAIN_FOR_LATE"));
}
