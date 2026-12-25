//! termd's S1 unit gates (docs/DESIGN.md, "S1 gates"), each against a private daemon.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::frame::{self, ty};
use g3d_wire::*;
use std::time::{Duration, Instant};

fn pid_alive(pid: u32) -> bool {
    // A zombie is still listed; read its state.
    ps_field(pid, "stat").is_some_and(|s| !s.starts_with('Z'))
}

fn wait_dead(pid: u32, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn handshake_refuses_another_major() {
    let d = Daemon::start();
    let mut s = std::os::unix::net::UnixStream::connect(&d.socket).unwrap();
    use std::io::{Read, Write};
    s.write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: [2, 0], client: "future".into() })).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let mut dec = FrameDecoder::default();
    dec.feed(&buf);
    let f = dec.next_frame().unwrap().unwrap();
    assert_eq!(f.ty, ty::ERROR);
    let e: WireError = serde_json::from_slice(&f.payload).unwrap();
    assert_eq!(e, WireError::new(code::VERSION, "daemon speaks 1.x; client sent 2.0"));

    let c = d.client();
    assert_eq!(c.welcome.proto, PROTO);
    assert_eq!(c.welcome.features, DAEMON_FEATURES);
    // 1.1: the namespace's identity, the brain's generation, the holder.
    assert_eq!(c.welcome.instance.as_ref().map(String::len), Some(16));
    assert_eq!(c.welcome.generation, Some(1));
    let holder = c.welcome.holder.clone().unwrap();
    assert_eq!(holder.pid, d.pid());
    assert_ne!(c.welcome.pid, Some(d.pid()), "WELCOME.pid is the brain's");
    assert_eq!(c.welcome.engine, "g3d-vt/0.1.0");
    // Started on an explicit --socket: there is no namespace to name.
    assert_eq!(c.welcome.ns, None);
}

#[test]
fn create_list_kill_and_if_exists() {
    let d = Daemon::start();
    let mut c = d.client();
    let r = create(&mut c, "t1", &["sh", "-c", "echo hi; exec sleep 100"], 80, 24);
    assert!(r.created && r.handle != 0 && r.pid != 0);
    let again =
        c.request::<CreateReply>(Op::Create(Create { id: "t1".into(), cols: 10, rows: 10, ..Default::default() }));
    assert_eq!(again.unwrap_err().code(), Some(code::EXISTS));
    let adopt: CreateReply = c
        .request(Op::Create(Create {
            id: "t1".into(),
            cols: 10,
            rows: 10,
            if_exists: Some(IfExists::Adopt),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!((adopt.created, adopt.handle, adopt.pid, adopt.cols, adopt.rows), (false, r.handle, r.pid, 80, 24));

    let bad =
        c.request::<CreateReply>(Op::Create(Create { id: "bad id".into(), cols: 1, rows: 1, ..Default::default() }));
    assert_eq!(bad.unwrap_err().code(), Some(code::BAD_REQUEST));
    let nope = c.request::<CreateReply>(Op::Create(Create {
        id: "t2".into(),
        argv: Some(vec!["/nonexistent/program".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    }));
    assert_eq!(nope.unwrap_err().code(), Some(code::SPAWN_FAILED));

    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), 1);
    let t = &l.terminals[0];
    assert_eq!((t.id.as_str(), t.handle, t.cols, t.rows), ("t1", r.handle, 80, 24));
    // What runs: `sh` resolved in the program's own PATH, then its arguments.
    assert!(t.argv[0].starts_with('/') && t.argv[0].ends_with("/sh"), "{:?}", t.argv);
    assert_eq!(t.argv[1..], ["-c", "echo hi; exec sleep 100"]);
    assert_eq!(t.argv, r.argv);

    // Unknown ops keep the connection.
    let raw = c.send_request(Op::Ping).unwrap();
    let _ = raw;
    c.send(&frame::encode(ty::REQUEST, 0, br#"{"req":99,"op":"teleport"}"#)).unwrap();
    loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            if h.req == 99 {
                assert_eq!(h.error.unwrap().code, code::UNKNOWN_OP);
                break;
            }
        }
    }

    let _: Empty = c.request(Op::Kill(Kill { id: "t1".into(), signal: None })).unwrap();
    assert!(wait_dead(r.pid, 3), "the program outlived kill");
    let l: ListReply = c.request(Op::List).unwrap();
    assert!(l.terminals.is_empty());
    let gone = c.request::<Empty>(Op::Kill(Kill { id: "t1".into(), signal: None }));
    assert_eq!(gone.unwrap_err().code(), Some(code::NO_TERMINAL));
}

#[test]
fn a_program_that_exits_leaves_exit_then_closed() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "sleep 0.3; printf bye; exit 3"], 40, 5);
    let s = subscribe(&mut c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    assert!(contains(&seen.output, b"bye"));
    let n = seen.events.len();
    assert_eq!(seen.events[n - 1], Event::Closed { ver: None });
    match &seen.events[n - 2] {
        Event::Exit { code, signal, seq, ver } => {
            assert_eq!(*ver, None);
            assert_eq!((*code, signal.as_deref()), (Some(3), None));
            assert_eq!(*seq, seen.next_seq.unwrap());
        }
        e => panic!("expected exit before closed, got {e:?}"),
    }
    assert!(s.handle != 0);
    let l: ListReply = c.request(Op::List).unwrap();
    assert!(l.terminals.is_empty());
}

#[test]
fn input_reaches_the_program_and_watch_is_read_only() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["cat"], 40, 5);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    c.input(s.handle, b"hello\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"hello\r\nhello\r\n"));

    let mut w = d.client();
    let ws = subscribe(&mut w, "t", Role::Watch, None);
    w.input(ws.handle, b"nope\r").unwrap();
    let mut wseen = Seen::default();
    read_until(&mut w, &mut wseen, 10, |s| {
        s.events.iter().any(|e| matches!(e, Event::Error { code, .. } if code == code::READ_ONLY))
    });

    // INPUT without a subscription.
    let mut x = d.client();
    x.input(s.handle, b"x").unwrap();
    let f = x.next_frame().unwrap();
    let ev: Event = serde_json::from_slice(&f.payload).unwrap();
    assert!(matches!(ev, Event::Error { code, .. } if code == code::NOT_SUBSCRIBED));
}

/// One INPUT far bigger than the kernel's PTY input queue (1 KiB on macOS, 4 KiB on Linux)
/// reaches a raw-mode program whole and in order: termd keeps what the PTY refuses and
/// writes it as the program reads.
#[test]
fn input_bigger_than_the_pty_queue_arrives_whole() {
    let d = Daemon::start();
    let mut c = d.client();
    const N: usize = 256 << 10;
    let script = format!("stty raw -echo; printf READY; head -c {N} | cksum; sleep 5");
    create(&mut c, "t", &["sh", "-c", &script], 80, 24);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    // On the screen, raw mode set: as output, or in the subscription's repaint when the program
    // printed it before the subscribe (a loaded machine).
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    // Text and newlines: nothing a raw tty still acts on (XON/XOFF, with IXON on).
    let data: Vec<u8> = (0..N).map(|i| b"abcdefghijklmnopqrstuvwxyz0123456789\n"[i % 37]).collect();
    c.input(s.handle, &data).unwrap();
    let mut ck = std::process::Command::new("cksum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    ck.stdin.take().unwrap().write_all(&data).unwrap();
    let want = String::from_utf8(ck.wait_with_output().unwrap().stdout).unwrap();
    let want = want.trim();
    read_until(&mut c, &mut seen, 20, |s| contains(&s.output, want.as_bytes()));
}

/// Two subscribers: one from the start (its emulator is the truth), one late (its
/// emulator is built from a repaint). Both must show the same screen.
fn repaint_matches(script: &str, check_alt: bool) {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", script], 60, 12);
    let early = subscribe(&mut c, "t", Role::Attach, None);
    let mut truth = Seen::default();
    read_until(&mut c, &mut truth, 10, |s| contains(&s.bytes, b"READY"));

    let mut late_c = d.client();
    let late = subscribe(&mut late_c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut late_c, &mut seen, 10, |s| !s.repaints.is_empty());
    assert_eq!(early.handle, late.handle);
    let (head, _) = &seen.repaints[0];
    assert_eq!((head.cols, head.rows, head.flags), (60, 12, 0));
    assert_eq!(head.seq, truth.next_seq.unwrap());

    let a = viewer(60, 12, &truth.bytes);
    let b = viewer(60, 12, &seen.bytes);
    assert_eq!(plain(&a), plain(&b), "plain text differs");
    assert_eq!(format(&a, g3d_vt::FormatKind::Vt), format(&b, g3d_vt::FormatKind::Vt), "styled text differs");
    assert_eq!((a.screen().cursor.x, a.screen().cursor.y), (b.screen().cursor.x, b.screen().cursor.y), "cursor");
    assert_eq!(a.active, b.active, "screen");
    if check_alt {
        assert_eq!(a.active, g3d_vt::ActiveScreen::Alternate);
    }
    for m in [
        g3d_vt::Mode::BracketedPaste,
        g3d_vt::Mode::CursorVisible,
        g3d_vt::Mode::CursorKeys,
        g3d_vt::Mode::MouseEventNormal,
        g3d_vt::Mode::MouseFormatSgr,
        g3d_vt::Mode::Wraparound,
        g3d_vt::Mode::Origin,
    ] {
        assert_eq!(a.modes.get(m), b.modes.get(m), "mode {m:?}");
    }
    assert_eq!(a.title, b.title, "title");
}

#[test]
fn repaint_rebuilds_the_primary_screen() {
    repaint_matches(
        r#"stty -opost; printf '\033]2;my title\007\033[?2004h\033[?1h'; i=0; while [ $i -lt 30 ]; do printf '\033[3%dmline %d \033[1mbold\033[0m tail\r\n' $((i%8)) $i; i=$((i+1)); done; printf '\033[5;7Hcursor\033[4 qREADY'; exec sleep 100"#,
        false,
    );
}

#[test]
fn repaint_rebuilds_the_alternate_screen() {
    repaint_matches(
        r#"stty -opost; printf 'primary text\r\n\033[?1049h\033[2J\033[H\033[7mvim-like\033[0m\r\n\033[?1000h\033[?1006h\033[?25l\033[3;4r\033[10;5HREADY'; exec sleep 100"#,
        true,
    );
}

/// A raw-tty viewer whose prior stream broke mid-escape-sequence (CSI, OSC, DCS) or inside an
/// open DEC 2026 synchronized-update frame recovers cleanly on the next `REPAINT`: replaying the
/// broken prefix followed by `REPAINT` into a fresh libghostty equals the live screen (and ends
/// mode 2026 without dispatching the aborted OSC).
#[test]
fn repaint_preamble_recovers_from_mid_csi_osc_dcs_and_sync_2026() {
    let d = Daemon::start();
    let mut early_c = d.client();
    let script = concat!(
        r#"stty -opost; printf '\033]2;live title\007\033[?2004h\033[?1h';"#,
        r#"printf '\033[31mline 1 \033[1mbold\033[0m\r\n\033[32mline 2\033[0m\r\n';"#,
        r#"printf '\033[4;5HcursorREADY'; exec cat"#,
    );
    create(&mut early_c, "t", &["sh", "-c", script], 60, 12);
    let _early = subscribe(&mut early_c, "t", Role::Attach, None);
    let mut truth_seen = Seen::default();
    read_until(&mut early_c, &mut truth_seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut late_c = d.client();
    let _late = subscribe(&mut late_c, "t", Role::Watch, None);
    let mut late_seen = Seen::default();
    read_until(&mut late_c, &mut late_seen, 10, |s| !s.repaints.is_empty());
    let (_, repaint_vt) = &late_seen.repaints[0];
    assert!(
        repaint_vt.starts_with(b"\x18\x1b\\\x1b[?2026l"),
        "REPAINT must start with CAN, ST, and DEC 2026 reset; got {:?}",
        &repaint_vt[..repaint_vt.len().min(24)]
    );

    let truth = viewer(60, 12, &truth_seen.bytes);
    // On the old preamble (which started with ESC `[?1049l` and DECSTR), `mid-osc-fg`,
    // `mid-osc-pwd`, `open-sync-2026`, and `open-sync-2026-and-mid-csi` fail on their own (the
    // old leading ESC dispatches the truncated OSC, and DECSTR leaves mode 2026 on). `mid-csi`
    // and `mid-dcs` also recover under libghostty-vt's anywhere-ESC transition and are included
    // here alongside the prefix assertion above to verify recovery under CAN + ST end to end.
    let broken_streams: &[(&str, &[u8])] = &[
        ("mid-csi", b"STALE-CSI\x1b[?1049h\x1b[38;2;255;0"),
        ("mid-osc-fg", b"STALE-OSC\x1b]10;#ff0000"),
        ("mid-osc-pwd", b"STALE-PWD\x1b]7;file://workstation/stale"),
        ("mid-dcs", b"STALE-DCS\x1bP+q54"),
        ("open-sync-2026", b"STALE-SYNC\x1b[?2026hinside-sync-frame"),
        ("open-sync-2026-and-mid-csi", b"STALE-BOTH\x1b[?2026hinside\x1b[38;5;"),
    ];
    for (label, broken) in broken_streams {
        let mut combined = Vec::with_capacity(broken.len() + repaint_vt.len());
        combined.extend_from_slice(broken);
        combined.extend_from_slice(repaint_vt);
        let recovered = viewer(60, 12, &combined);
        assert_eq!(plain(&recovered), plain(&truth), "{label}: plain text differs");
        assert_eq!(
            format(&recovered, g3d_vt::FormatKind::Vt),
            format(&truth, g3d_vt::FormatKind::Vt),
            "{label}: styled text differs"
        );
        assert_eq!(
            (recovered.screen().cursor.x, recovered.screen().cursor.y),
            (truth.screen().cursor.x, truth.screen().cursor.y),
            "{label}: cursor differs"
        );
        assert_eq!(recovered.active, truth.active, "{label}: active screen differs");
        assert!(
            !recovered.modes.get(g3d_vt::Mode::SynchronizedOutput),
            "{label}: DEC 2026 synchronized output stayed on after REPAINT"
        );
        for m in [
            g3d_vt::Mode::BracketedPaste,
            g3d_vt::Mode::CursorVisible,
            g3d_vt::Mode::CursorKeys,
            g3d_vt::Mode::MouseEventNormal,
            g3d_vt::Mode::MouseFormatSgr,
            g3d_vt::Mode::Wraparound,
            g3d_vt::Mode::Origin,
        ] {
            assert_eq!(recovered.modes.get(m), truth.modes.get(m), "{label}: mode {m:?} differs");
        }
        assert_eq!(recovered.title, truth.title, "{label}: title differs");
        assert_eq!(recovered.default_fg, truth.default_fg, "{label}: fg_color differs");
        assert_eq!(recovered.pwd, truth.pwd, "{label}: pwd differs");
    }
}

#[test]
fn subscribe_cut_mid_escape_sequence_continues_it() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", r#"printf 'abc\033[3'; sleep 1.5; printf '1mRED\033[0m'; exec sleep 100"#],
        40,
        5,
    );
    std::thread::sleep(Duration::from_millis(600));
    subscribe(&mut c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"RED"));
    let v = viewer(40, 5, &seen.bytes);
    let text = plain(&v);
    assert!(text.starts_with("abcRED"), "screen is {text:?} (without the continuation it reads abc1mRED)");
}

#[test]
fn resize_event_seq_is_exact() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", r#"trap 'printf "SIZE[%s]" "$(stty size)"' WINCH; printf READY; while :; do sleep 0.05; done"#],
        80,
        24,
    );
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Own,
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
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 100, rows: 30 })).unwrap();
    // A watcher can't resize.
    let mut w = d.client();
    let ws = subscribe(&mut w, "t", Role::Watch, None);
    assert_eq!(
        w.request::<Empty>(Op::Resize(Resize { handle: ws.handle, cols: 10, rows: 10 })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    let mut offset_of_size = None;
    let mut seq_at_size = 0;
    read_until(&mut c, &mut seen, 10, |s| {
        if offset_of_size.is_none()
            && let Some(Event::Size { seq, cols: 100, rows: 30 }) = s.events.last()
        {
            offset_of_size = Some(s.output.len());
            seq_at_size = *seq;
        }
        contains(&s.output, b"SIZE[30 100]")
    });
    let at = offset_of_size.expect("a size event");
    let pos = seen.output.windows(12).position(|w| w == b"SIZE[30 100]").unwrap();
    assert!(pos >= at, "the program's new-size output arrived before the size event");
    assert!(seq_at_size > 0);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!((l.terminals[0].cols, l.terminals[0].rows), (100, 30));
    assert_eq!(l.terminals[0].subscribers, SubscriberCounts { own: 1, attach: 0, watch: 1 });
}

#[test]
fn take_moves_ownership_and_demotes_the_old_owner() {
    let d = Daemon::start();
    let mut a = d.client();
    create(&mut a, "t", &["sleep", "100"], 80, 24);
    let sa = a
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: Some(90),
            rows: Some(20),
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
    assert_eq!((sa.cols, sa.rows), (90, 20));
    let mut b = d.client();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    // The taker: its reply, then the size event.
    let req = b
        .send_request(Op::Take(Take { handle: sb.handle, cols: Some(70), rows: Some(10), ..Default::default() }))
        .unwrap();
    let mut order = Vec::new();
    while !(order.iter().any(|o| o == "size") && order.iter().any(|o| o == "reply")) {
        let f = b.next_frame().unwrap();
        match f.ty {
            ty::REPLY => {
                let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(h.req, req);
                let r: TakeReply = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(r.role, Role::Own);
                order.push("reply".to_owned());
            }
            ty::EVENT => {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                order.push(v["ev"].as_str().unwrap().to_owned());
            }
            _ => {}
        }
    }
    let at =
        |o: &[String], what: &str| o.iter().position(|x| x == what).unwrap_or_else(|| panic!("no {what} in {o:?}"));
    assert!(at(&order, "reply") < at(&order, "size"), "taker saw {order:?}");
    // The old owner: `role` first, so it knows the size is no longer its own.
    let mut seen = Seen::default();
    read_until(&mut a, &mut seen, 5, |s| s.events.iter().any(|e| matches!(e, Event::Size { cols: 70, rows: 10, .. })));
    assert!(at(&seen.trace, "role") < at(&seen.trace, "size"), "old owner saw {:?}", seen.trace);
    assert!(seen.events.contains(&Event::Role { role: Role::Attach, reason: None }));
    assert_eq!(
        a.request::<Empty>(Op::Resize(Resize { handle: sa.handle, cols: 10, rows: 10 })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    // Subscribing as `own` with a size takes it too; the demoted owner hears `role`, then `size`.
    let mut c = d.client();
    let _: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Own, None, Some((60, 15)))).unwrap();
    let mut bseen = Seen::default();
    let is_new_size = |e: &Event| matches!(e, Event::Size { cols: 60, rows: 15, .. });
    read_until(&mut b, &mut bseen, 5, |s| s.events.iter().any(is_new_size));
    let role =
        bseen.events.iter().position(|e| *e == Event::Role { role: Role::Attach, reason: None }).expect("a role event");
    assert!(role < bseen.events.iter().position(is_new_size).unwrap(), "{:?}", bseen.events);
}

#[test]
fn queries_are_answered_exactly_once() {
    let d = Daemon::start();
    let mut c = d.client();
    // Two raw subscribers see the query; neither answers. termd answers once.
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -echo -icanon min 0 time 10; printf '\033[c\033[6n\033]11;?\033\\'; sleep 0.5; x=$(dd bs=512 count=1 2>/dev/null | od -An -c | tr -d ' \n'); printf 'GOT[%s]' "$x"; exec sleep 100"#,
        ],
        40,
        5,
    );
    let _a = subscribe(&mut c, "t", Role::Attach, None);
    let mut w = d.client();
    let _b = subscribe(&mut w, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"]") && contains(&s.output, b"GOT["));
    let out = String::from_utf8_lossy(&seen.output).into_owned();
    let got = &out[out.find("GOT[").unwrap()..];
    assert_eq!(got.matches("?62;22c").count(), 1, "DA1 answers: {got}");
    assert_eq!(got.matches("R").count(), 1, "CPR answers: {got}");
    assert_eq!(got.matches("rgb:1010/1212/1414").count(), 1, "OSC 11 answers: {got}");
}

#[test]
fn view_scrolls_back_and_stays_anchored() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -opost; i=0; while [ $i -lt 100 ]; do printf 'L%03d\r\n' $i; i=$((i+1)); done; printf READY; read x; printf 'M1\r\nM2\r\nM3\r\n'; exec sleep 100"#,
        ],
        20,
        5,
    );
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: Some(10), live: None })).unwrap();
    assert_eq!(v.offset, 10);
    assert!(v.max >= 96);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 2);
    let (h, vt) = seen.repaints.last().unwrap().clone();
    assert_eq!(h.flags, frame::REPAINT_FLAG_VIEW);
    let vw = viewer(20, 5, &vt);
    let rows: Vec<String> = plain(&vw).lines().map(|l| l.trim_end().to_owned()).collect();
    assert_eq!(rows[0], "L086", "view top: {rows:?}");

    // New output while viewing: no OUTPUT reaches this subscriber; the view stays put.
    let mut other = d.client();
    let os = subscribe(&mut other, "t", Role::Attach, None);
    other.input(os.handle, b"\r").unwrap();
    let mut oseen = Seen::default();
    read_until(&mut other, &mut oseen, 5, |s| contains(&s.output, b"M3"));
    let before = seen.output.len();
    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: Some(1), live: None })).unwrap();
    // Four new rows (the echoed Enter, M1, M2, M3): the view moved back with them, then one more.
    assert_eq!(v.offset, 15);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 3);
    assert_eq!(seen.output.len(), before, "OUTPUT arrived while scrolled back");
    let (_, vt) = seen.repaints.last().unwrap().clone();
    let rows: Vec<String> = plain(&viewer(20, 5, &vt)).lines().map(|l| l.trim_end().to_owned()).collect();
    assert_eq!(rows[0], "L085");

    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: None, live: Some(true) })).unwrap();
    assert_eq!(v.offset, 0);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 4);
    let (h, _) = seen.repaints.last().unwrap();
    assert_eq!(h.flags, 0);
    let live = viewer(20, 5, &seen.repaints.last().unwrap().1);
    assert!(plain(&live).contains("M3"));
}

/// Scrolled-back `Op::View` anchor stays pinned to its history row across suspend + new output +
/// unsuspend, and cleanly resets to live on `Op::Resize` (matching `PROTOCOL.md` / `owner.rs`).
#[test]
fn view_anchor_survives_suspend_output_and_resets_on_resize() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -opost; i=0; while [ $i -lt 80 ]; do printf 'LINE-%03d-body\r\n' $i; i=$((i+1)); done; printf READY; read x; printf 'EXTRA1\r\nEXTRA2\r\nEXTRA3\r\nDONE'; exec sleep 100"#,
        ],
        20,
        5,
    );
    let mut own = d.client();
    let os = subscribe(&mut own, "t", Role::Own, None);
    let mut oseen = Seen::default();
    read_until(&mut own, &mut oseen, 5, |s| contains(&s.bytes, b"READY"));

    let s = subscribe(&mut c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 5, |s| !s.repaints.is_empty());

    // Scroll back 30 rows into history.
    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: Some(30), live: None })).unwrap();
    assert_eq!(v.offset, 30);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 2);
    let before_top =
        plain(&viewer(20, 5, &seen.repaints.last().unwrap().1)).lines().next().unwrap_or("").trim_end().to_owned();
    assert!(before_top.starts_with("LINE-04"), "unexpected initial view top: {before_top:?}");

    // Suspend while scrolled back, emit new output, then unsuspend: view repaint must still be
    // anchored on the exact same history row (not jumped to row 0 or live).
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(s.handle), all: None, suspended: true })).unwrap();
    own.input(os.handle, b"\r").unwrap();
    read_until(&mut own, &mut oseen, 5, |s| contains(&s.bytes, b"DONE"));

    let repaints_before = seen.repaints.len();
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(s.handle), all: None, suspended: false })).unwrap();
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() > repaints_before);
    let (h, vt) = seen.repaints.last().unwrap().clone();
    assert_eq!(h.flags, frame::REPAINT_FLAG_VIEW);
    let after_unsuspend = plain(&viewer(20, 5, &vt)).lines().next().unwrap_or("").trim_end().to_owned();
    assert_eq!(after_unsuspend, before_top, "view anchor drifted across suspend+output+unsuspend");

    // Explicit resize clears views and repaints live cleanly.
    let repaints_before = seen.repaints.len();
    let _: Empty = own.request(Op::Resize(Resize { handle: os.handle, cols: 14, rows: 5 })).unwrap();
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() > repaints_before);
    let (h, vt) = seen.repaints.last().unwrap().clone();
    assert_eq!(h.flags, 0, "resize must return scrolled-back view to live");
    assert!(plain(&viewer(14, 5, &vt)).contains("DONE"));
}

#[test]
fn history_rows_land_in_the_viewers_scrollback() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -opost; i=0; while [ $i -lt 50 ]; do printf 'H%02d\r\n' $i; i=$((i+1)); done; printf READY; exec sleep 100"#,
        ],
        20,
        5,
    );
    std::thread::sleep(Duration::from_millis(500));
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Watch,
            history_rows: Some(10),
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
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 5, |s| !s.repaints.is_empty());
    let v = viewer(20, 5, &seen.bytes);
    assert_eq!(v.screen().scrollback_len(), 10, "exactly the history rows, no blank padding");
    let all = format_screen(&v);
    let lines: Vec<&str> = all.lines().map(str::trim_end).collect();
    assert_eq!(&lines[..3], ["H36", "H37", "H38"], "{lines:?}");
    assert!(plain(&v).contains("READY"));
    let cap: CaptureReply =
        c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: Some(3), unwrap: None })).unwrap();
    assert_eq!(cap.rows, 8);
    assert!(cap.text.starts_with("H43\nH44\nH45\nH46"), "{:?}", cap.text);
    let _ = s;
}

fn format_screen(t: &g3d_vt::Terminal) -> String {
    let total = t.screen().total_rows();
    let opts = g3d_vt::FormatOptions::plain(false, false);
    String::from_utf8_lossy(&g3d_vt::format_rows(t, 0, total.saturating_sub(1), opts)).into_owned()
}

#[test]
fn lossy_subscriber_that_falls_behind_is_resynced() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "printf READY; read x; seq 1 3000000; printf DONE; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    // Don't read until the queue has passed 4 MiB and termd has dropped it: seen in the status
    // document from another connection, not assumed from a wait (a loaded machine floods slowly).
    let mut w = d.client();
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let st = w.request::<StatusReply>(Op::Status).unwrap().status;
        if st.terminals[0].subscribers.iter().any(|s| s.lagging) {
            break;
        }
        assert!(Instant::now() < until, "a subscriber that reads nothing never lagged: {:?}", st.terminals[0]);
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(w);
    read_until(&mut c, &mut seen, 60, |s| {
        contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE")
            || s.repaints.len() > 1
                && s.next_seq == s.repaints.last().map(|r| r.0.seq)
                && contains(&s.repaints.last().unwrap().1, b"DONE")
    });
    read_until(&mut c, &mut seen, 10, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "modes"));
    let lagged = seen.events.iter().find_map(|e| match e {
        Event::Lagged { dropped, seq } => Some((*dropped, *seq)),
        _ => None,
    });
    let (dropped, seq) = lagged.expect("a lagged event");
    assert!(dropped > 0);
    assert!(seen.repaints.len() >= 2, "a repaint after the lag");
    // One `lagged`, then the repaint it names: never a run of them.
    let p = seen.trace.iter().position(|t| t == "lagged").unwrap();
    assert_eq!(seen.trace[p + 1], format!("repaint@{seq}"), "after lagged: {:?}", &seen.trace[p..]);
    assert_eq!(seen.trace[p + 2], "modes", "the state follows the repaint: {:?}", &seen.trace[p..]);
    assert!(seen.gaps.is_empty(), "output after the resync continues at the repaint's seq: {:?}", seen.gaps);
}

#[test]
fn blocking_owner_sees_every_byte_of_a_flood() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", "stty -opost; printf READY; read x; seq 1 300000; printf DONE; exec sleep 100"],
        80,
        24,
    );
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Own,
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
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    // Read slowly at first, so the daemon has to hold the program back.
    std::thread::sleep(Duration::from_secs(2));
    read_until(&mut c, &mut seen, 60, |s| contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE"));
    assert!(seen.gaps.is_empty(), "seq gaps: {:?}", seen.gaps);
    assert!(!seen.events.iter().any(|e| matches!(e, Event::Lagged { .. })));
    let text = String::from_utf8_lossy(&seen.output).into_owned();
    let start = text.find("READY").map_or(0, |i| i + 5);
    let body = &text[start..text.rfind("DONE").unwrap()];
    let lines: Vec<&str> = body.split('\n').filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 300000);
    for (i, l) in lines.iter().enumerate() {
        assert_eq!(l.trim_start_matches('\r').trim_end_matches('\r'), (i + 1).to_string(), "line {i}");
    }
}

#[test]
fn kill_outlasts_a_program_that_ignores_hangup() {
    let d = Daemon::start();
    let mut c = d.client();
    let r = create(&mut c, "t", &["sh", "-c", "trap '' HUP; while :; do sleep 0.1; done"], 40, 5);
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    let _: Empty = c.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(wait_dead(r.pid, 3), "the HUP-ignoring program survived kill");
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_panicking_owner_thread_closes_only_its_terminal() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "a", &["cat"], 40, 5);
    create(&mut c, "b", &["cat"], 40, 5);
    let sa = subscribe(&mut c, "a", Role::Attach, None);
    let mut seen = Seen::default();
    c.input(sa.handle, b"\x00g3d-termd-test-panic\x00").unwrap();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
    let mut c2 = d.client();
    let sb = subscribe(&mut c2, "b", Role::Attach, None);
    c2.input(sb.handle, b"still here\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c2, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
    assert!(d.log().contains("panicked"));
}

#[test]
fn a_second_daemon_on_the_namespace_is_refused() {
    let d = Daemon::start();
    let out = std::process::Command::new(bin()).arg("--socket").arg(&d.socket).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another g3d-termd") && err.contains(&format!("pid {}", d.pid())), "{err}");
    // The first still serves.
    let mut c = d.client();
    let _: Empty = c.request(Op::Ping).unwrap();
}

#[test]
fn idle_exit_removes_the_socket() {
    let mut d = Daemon::start_with(&["--idle-exit", "1"]);
    let until = Instant::now() + Duration::from_secs(10);
    let mut child = d.child.take().unwrap();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success());
            break;
        }
        assert!(Instant::now() < until, "daemon did not idle-exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!d.socket.exists());
}

/// A log that can't be written (a full disk, a closed pipe) doesn't stop the daemon from
/// stopping: its idle exit still runs, and logs on the way out.
#[test]
fn an_unwritable_log_does_not_wedge_the_daemon() {
    use std::os::unix::fs::DirBuilderExt;
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ulog{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let socket = dir.join("t.sock");
    let mut child = std::process::Command::new(bin())
        .arg("--socket")
        .arg(&socket)
        .args(["--idle-exit", "1"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take()); // every later log write fails with EPIPE
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            panic!("the daemon did not idle-exit with its log unwritable");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stop_kills_every_terminal_and_exits() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let a = create(&mut c, "a", &["sleep", "100"], 40, 5);
    let b = create(&mut c, "b", &["sh"], 40, 5);
    let _: Empty = c.request(Op::Stop).unwrap();
    let mut child = d.child.take().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "daemon did not exit after stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_dead(a.pid, 3) && wait_dead(b.pid, 3));
    assert!(!d.socket.exists());
}

#[test]
fn a_crashed_daemon_takes_its_shells_down() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let a = create(&mut c, "a", &["sh"], 40, 5);
    let b = create(&mut c, "b", &["sleep", "100"], 40, 5);
    let mut child = d.child.take().unwrap();
    child.kill().unwrap(); // SIGKILL: no cleanup runs
    child.wait().unwrap();
    // Every PTY master closed with the process: the kernel hangs up each session.
    assert!(wait_dead(a.pid, 3), "shell survived the daemon");
    assert!(wait_dead(b.pid, 3), "sleep survived the daemon");
}

#[test]
fn flood_in_several_terminals_stays_bounded() {
    let d = Daemon::start();
    let n = 4;
    let mut clients = Vec::new();
    for i in 0..n {
        let mut c = d.client();
        let id = format!("f{i}");
        create(
            &mut c,
            &id,
            &["sh", "-c", "stty -opost; printf READY; read x; seq 1 300000; printf DONE; exec sleep 100"],
            80,
            24,
        );
        let s = c
            .request::<SubscribeReply>(Op::Subscribe(Subscribe {
                id,
                mode: Mode::Raw,
                role: Role::Own,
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
        let mut seen = Seen::default();
        read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
        clients.push((c, s.handle, seen));
    }
    for (c, h, _) in &mut clients {
        c.input(*h, b"\r").unwrap();
    }
    // The brain holds the emulators; the holder holds only fds.
    let pid = d.brain_pid();
    let mut peak_rss_kb = 0u64;
    let handles: Vec<_> = clients
        .into_iter()
        .map(|(mut c, _, mut seen)| {
            std::thread::spawn(move || {
                read_until(&mut c, &mut seen, 120, |s| {
                    contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE")
                });
                seen
            })
        })
        .collect();
    while handles.iter().any(|h| !h.is_finished()) {
        peak_rss_kb = peak_rss_kb.max(rss_kb(pid));
        std::thread::sleep(Duration::from_millis(50));
    }
    for h in handles {
        let seen = h.join().unwrap();
        assert!(seen.gaps.is_empty(), "gaps: {:?}", seen.gaps);
        let text = String::from_utf8_lossy(&seen.output).into_owned();
        let body = &text[text.find("READY").map_or(0, |i| i + 5)..text.rfind("DONE").unwrap()];
        assert_eq!(body.split('\n').filter(|l| !l.is_empty()).count(), 300000);
    }
    eprintln!("flood: daemon peak RSS {} MiB for {n} terminals", peak_rss_kb / 1024);
    assert!(peak_rss_kb < 200 * 1024, "daemon RSS {} KiB is over the 200 MiB ceiling", peak_rss_kb);
}

/// The program rings and retitles without pause; two clients stop reading (one raw, one
/// `mode: "none"`). Events count against a subscriber's queue like output and are dropped
/// with it, so the daemon stays small (and the client that reads keeps its pace: printed,
/// not asserted, as the suite's other floods share the CPU). Each
/// stalled client, once it reads again, gets one `lagged`, then a repaint (raw) or a
/// `size` (none), then the terminal's state.
#[test]
fn stalled_subscribers_do_not_hoard_events() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"printf READY; read x; i=0; while :; do i=$((i+1)); printf '\a\a\a\a\a\a\a\a\033]2;t%d\007' $i; done"#,
        ],
        80,
        24,
    );
    let s = c.request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    let pid = d.brain_pid();
    // Reads for at least `secs` and `min_bytes` of output, sampling the daemon's memory:
    // (output bytes per second, peak RSS KiB).
    let read_for = |c: &mut Client, secs: f64, min_bytes: u64| {
        let t0 = Instant::now();
        let mut last = t0;
        let (mut bytes, mut peak) = (0u64, rss_kb(pid));
        while t0.elapsed().as_secs_f64() < secs || bytes < min_bytes {
            assert!(t0.elapsed() < Duration::from_secs(90), "the flood made {bytes} B in 90 s");
            let f = c.next_frame().unwrap();
            if f.ty == ty::OUTPUT {
                bytes += f.payload.len() as u64 - 8;
            }
            if last.elapsed() > Duration::from_millis(100) {
                peak = peak.max(rss_kb(pid));
                last = Instant::now();
            }
        }
        (bytes as f64 / t0.elapsed().as_secs_f64(), peak)
    };
    let (alone, base_rss) = read_for(&mut c, 1.5, 0);

    let mut raw = stalled_client(&d);
    let _: SubscribeReply = raw.request(sub_req("t", Mode::Raw, Role::Watch, None, None)).unwrap();
    let mut none = stalled_client(&d);
    let _: SubscribeReply = none.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    // 8 MiB of output carries well over 4 MiB of events too: both stalled queues overflow.
    let (stalled, peak) = read_for(&mut c, 6.0, 8 << 20);
    eprintln!(
        "events flood: {:.1} MB/s alone, {:.1} MB/s beside two stalled clients; RSS {} -> peak {} MiB",
        alone / 1e6,
        stalled / 1e6,
        base_rss / 1024,
        peak / 1024
    );
    assert!(peak < base_rss + 48 * 1024, "the daemon grew from {base_rss} KiB to {peak} KiB");

    // The stalled raw client reads again: one lagged, the repaint it names, the state.
    let mut rs = Seen::default();
    read_until(&mut raw, &mut rs, 20, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "title"));
    let p = rs.trace.iter().position(|t| t == "lagged").unwrap();
    let Some(Event::Lagged { dropped, seq }) = rs.events.iter().find(|e| matches!(e, Event::Lagged { .. })).cloned()
    else {
        unreachable!()
    };
    assert!(dropped > 0);
    assert_eq!(
        &rs.trace[p + 1..p + 4],
        [format!("repaint@{seq}"), "modes".into(), "title".into()],
        "{:?}",
        &rs.trace[p..]
    );

    // The `mode: "none"` client: one lagged (no output to drop), its size, the state.
    let mut ns = Seen::default();
    read_until(&mut none, &mut ns, 20, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "title"));
    let p = ns.trace.iter().position(|t| t == "lagged").unwrap();
    assert_eq!(&ns.trace[p + 1..p + 4], ["size", "modes", "title"], "{:?}", &ns.trace[p..]);
    let lag_seq = ns.events.iter().find_map(|e| match e {
        Event::Lagged { dropped: 0, seq } => Some(*seq),
        _ => None,
    });
    let lag_seq = lag_seq.expect("lagged with nothing dropped");
    assert!(ns.events.contains(&Event::Size { cols: 80, rows: 24, seq: lag_seq }));
    let mut k = d.client();
    let _: Empty = k.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
}

/// An owner that stops reading holds the program back (flow `block`). Taking the terminal
/// demotes it to a lossy `attach`, so the program runs again for the taker.
#[test]
fn taking_from_a_wedged_owner_frees_the_terminal() {
    let d = Daemon::start();
    let mut a = stalled_client(&d);
    create(&mut a, "t", &["yes"], 80, 24);
    let _: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut l = d.client();
    let mut seq_now = || l.request::<ListReply>(Op::List).unwrap().terminals[0].seq;
    let until = Instant::now() + Duration::from_secs(10);
    let frozen = loop {
        let s0 = seq_now();
        std::thread::sleep(Duration::from_millis(300));
        let s1 = seq_now();
        if s1 == s0 && s1 > 0 {
            break s1;
        }
        assert!(Instant::now() < until, "the wedged owner never held the program back");
    };

    let mut b = d.client();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::Raw, Role::Attach, None, None)).unwrap();
    let r: TakeReply =
        b.request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30), ..Default::default() })).unwrap();
    assert_eq!(r.role, Role::Own);
    let mut seen = Seen::default();
    read_until(&mut b, &mut seen, 10, |s| s.output.len() > 4 << 20);
    assert!(seen.gaps.is_empty(), "the taker owns with flow block: no gaps {:?}", seen.gaps);
    // `list` says so too, once it has caught up: a terminal's listed seq is published a moment
    // after a chunk has gone to its subscribers, so a `list` asked just as the taker's stream
    // crossed the mark can read one chunk short of it (it did, once, on a busy machine).
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let after = seq_now();
        if after > frozen + (4 << 20) {
            break;
        }
        assert!(Instant::now() < until, "the program stayed frozen at {frozen} (now {after})");
        std::thread::sleep(Duration::from_millis(5));
    }
    let l2: ListReply = l.request(Op::List).unwrap();
    assert_eq!(l2.terminals[0].subscribers, SubscriberCounts { own: 1, attach: 1, watch: 0 });
}

/// `modes` is sent when a mode changes and, for a late subscriber, right after it joins,
/// with the title: a client that runs no emulator knows whether the program wants the
/// wheel (PROTOCOL.md, `view`).
#[test]
fn a_new_subscriber_learns_the_terminals_state() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"printf '\033]2;state title\007\033[?1049h\033[?1002h\033[?1006h\033[?2004hREADY'; exec sleep 100"#,
        ],
        40,
        10,
    );
    let until = Instant::now() + Duration::from_secs(10);
    while c.request::<ListReply>(Op::List).unwrap().terminals[0].title != "state title" {
        assert!(Instant::now() < until, "the title never arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    let want = Modes {
        alt: true,
        mouse: true,
        mouse_sgr: true,
        bracketed_paste: true,
        app_cursor: false,
        focus: false,
        mouse_tracking: Some(MouseTracking::Button),
        mouse_format: Some(MouseFormat::Sgr),
        kitty_keyboard: None,
    };
    for (mode, first) in [(Mode::Raw, Some("repaint@")), (Mode::None, None)] {
        let mut s = d.client();
        let _: SubscribeReply = s.request(sub_req("t", mode, Role::Watch, None, None)).unwrap();
        let mut seen = Seen::default();
        read_until(&mut s, &mut seen, 5, |s| s.events.len() >= 2);
        let rest = match first {
            Some(p) => {
                assert!(seen.trace[0].starts_with(p), "{mode:?}: {:?}", seen.trace);
                &seen.trace[1..]
            }
            None => &seen.trace[..],
        };
        assert_eq!(&rest[..2], ["modes", "title"], "{mode:?}: {:?}", seen.trace);
        assert_eq!(seen.events[0], Event::Modes(want), "{mode:?}");
        assert_eq!(seen.events[1], Event::Title { title: "state title".into() });
    }
}

/// A daemonized namespace's log rotates at --log-max-bytes: the holder moves it to `.1`, and the
/// brain, which shares the file, follows it to the new one.
#[test]
fn a_daemonized_log_rotates_and_the_brain_follows() {
    use std::os::unix::fs::DirBuilderExt;
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let (socket, log) = (dir.join("termd-rot.sock"), dir.join("termd-rot.log"));
    // Stops the namespace however the test ends: `stop`, else SIGKILL to the holder by its lock.
    struct Guard(std::path::PathBuf, std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Ok(mut c) = Client::connect(&self.0, "test") {
                let _ = c.request::<Empty>(Op::Stop);
            }
            let lock = std::fs::read_to_string(format!("{}.lock", self.0.display())).unwrap_or_default();
            if let Ok(pid) = lock.trim().parse::<i32>() {
                std::thread::sleep(Duration::from_millis(500));
                if ps_field(pid as u32, "command").is_some_and(|c| c.contains("g3d-termd")) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
            if !std::thread::panicking() {
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
    }
    let st = std::process::Command::new(bin())
        .args(["--ns", "rot", "--daemon", "--idle-exit", "0", "--env-source", "daemon", "--log-max-bytes", "4096"])
        .args(["--brain-watchdog", "1"])
        .env("G3D_TERMD_DIR", &dir)
        .status()
        .unwrap();
    assert!(st.success());
    let _g = Guard(socket.clone(), dir.clone());
    let until = Instant::now() + Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < until, "the daemon did not come up");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut c = Client::connect(&socket, "test").unwrap();
    let old = dir.join("termd-rot.log.1");
    let until = Instant::now() + Duration::from_secs(20);
    let mut n = 0;
    while !old.exists() {
        assert!(Instant::now() < until, "the log never rotated: {}", std::fs::read_to_string(&log).unwrap_or_default());
        create(&mut c, &format!("t{n}"), &["true"], 20, 5);
        n += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    // The brain's next line lands in the new file, after the holder's note.
    create(&mut c, "after", &["true"], 20, 5);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let now = std::fs::read_to_string(&log).unwrap_or_default();
        if now.contains("terminal after (handle") {
            assert!(now.contains("log rotated at 4096 bytes"), "{now}");
            assert!(std::fs::metadata(&old).unwrap().len() >= 4096);
            break;
        }
        assert!(Instant::now() < until, "the brain did not follow the rotated log: {now}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn plain_unwrapped(t: &g3d_vt::Terminal) -> String {
    let s = t.screen();
    let total = s.total_rows();
    let active_start = total.saturating_sub(s.rows);
    let opts = g3d_vt::FormatOptions::plain(true, true);
    String::from_utf8_lossy(&g3d_vt::format_rows(t, active_start, total.saturating_sub(1), opts)).into_owned()
}

/// T1: A mid-session `REPAINT` must preserve soft-wrap metadata (`row.wrap`), not turn wrapped
/// rows into hard `\r\n` line breaks — both for unwrapped logical-line text extraction and for
/// subsequent resize reflow on the viewer.
#[test]
fn repaint_preserves_soft_wraps_and_reflows_identically() {
    let d = Daemon::start();
    let mut c = d.client();
    // 60-col terminal:
    // - 95-char styled ASCII line soft-wrapping across 2 rows;
    // - 59-char prefix + wide CJK ("漢語tail") triggering a col-59 spacer-head soft wrap;
    // - explicit hard newline + READY.
    let script = format!(
        "stty -opost; printf '\\033[32m{}\\033[0m\\r\\n{}漢語tail\\r\\nHARD\\r\\nREADY'; exec sleep 100",
        "a".repeat(55) + &"b".repeat(40),
        "x".repeat(59),
    );
    create(&mut c, "t", &["sh", "-c", &script], 60, 12);
    let _early = subscribe(&mut c, "t", Role::Attach, None);
    let mut truth = Seen::default();
    read_until(&mut c, &mut truth, 10, |s| contains(&s.bytes, b"READY"));

    let mut late_c = d.client();
    let _late = subscribe(&mut late_c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut late_c, &mut seen, 10, |s| !s.repaints.is_empty());

    let mut a = viewer(60, 12, &truth.bytes);
    let mut b = viewer(60, 12, &seen.bytes);
    assert_eq!(plain(&a), plain(&b), "60x12 visual rows differ");
    assert_eq!(plain_unwrapped(&a), plain_unwrapped(&b), "REPAINT turned soft-wrapped rows into hard line breaks");

    // Reflow both viewers to 110x12 without server assistance: both must unwrap onto single rows.
    a.resize(110, 12);
    b.resize(110, 12);
    assert_eq!(plain(&a), plain(&b), "reflow after REPAINT diverged from live viewer");
}

/// T2: When a primary-screen resize grows width or height with non-empty daemon scrollback,
/// `termd` pulls scrolled-off history rows back onto the active grid. A raw viewer with
/// `scrollback = 0` cannot synthesize those rows on its own, so `termd` must follow `EVENT size`
/// with a live `REPAINT` at that `seq`.
#[test]
fn resize_pulling_scrollback_onto_screen_repaints_zero_scrollback_viewer() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            "stty -opost; i=0; while [ $i -lt 15 ]; do printf 'R%02d\\r\\n' $i; i=$((i+1)); done; printf READY; exec sleep 100",
        ],
        40,
        6,
    );
    let s = c.request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();

    // Drive a zero-scrollback viewer (matching the wall's viewer contract) in exact wire order.
    let mut v = g3d_vt::Terminal::with_scrollback(40, 6, 0);
    let mut vs = g3d_vt::Stream::new();

    let mut seen = Seen::default();
    let until = Instant::now() + Duration::from_secs(10);
    while !contains(&seen.bytes, b"READY") {
        assert!(Instant::now() < until, "timed out waiting for READY");
        let f = c.next_frame().unwrap();
        match f.ty {
            ty::OUTPUT => {
                let (_, bytes) = frame::parse_output(&f.payload).unwrap();
                vs.process(bytes, &mut v);
            }
            ty::REPAINT => {
                let (_, vt) = frame::parse_repaint(&f.payload).unwrap();
                vs.process(vt, &mut v);
            }
            _ => {}
        }
        seen.take(&f);
    }

    let repaints_before = seen.repaints.len();
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 60, rows: 12 })).unwrap();

    // Read until the post-resize repaint arrives (or time out briefly if missing).
    let resize_deadline = Instant::now() + Duration::from_secs(2);
    while seen.repaints.len() <= repaints_before && Instant::now() < resize_deadline {
        c.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let Ok(f) = c.next_frame() else { break };
        match f.ty {
            ty::OUTPUT => {
                let (_, bytes) = frame::parse_output(&f.payload).unwrap();
                vs.process(bytes, &mut v);
            }
            ty::REPAINT => {
                let (head, vt) = frame::parse_repaint(&f.payload).unwrap();
                v.resize(usize::from(head.cols), usize::from(head.rows));
                vs.process(vt, &mut v);
            }
            ty::EVENT => {
                if let Ok(Event::Size { cols, rows, .. }) = serde_json::from_slice::<Event>(&f.payload) {
                    v.resize(usize::from(cols), usize::from(rows));
                }
            }
            _ => {}
        }
        seen.take(&f);
    }
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();

    let cap: CaptureReply =
        c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None })).unwrap();
    let want_lines: Vec<&str> = cap.text.lines().map(str::trim_end).collect();
    let got_text = plain(&v);
    let got_lines: Vec<&str> = got_text.lines().map(str::trim_end).collect();
    assert!(
        seen.repaints.len() > repaints_before,
        "expected a live REPAINT after primary-screen resize with scrollback; trace={:?}",
        seen.trace
    );
    assert_eq!(got_lines, want_lines, "zero-scrollback viewer diverged after resize");
}

/// A `capture` reply fits `max_frame` as it goes on the wire, or the request is refused
/// (`too_large`) and the connection stays. The text travels as JSON, where each ESC of a styled
/// capture is six bytes: a capture under the limit as text can be over it as a frame, and a
/// client that gets such a frame must close the connection, every subscription with it.
#[test]
fn a_capture_too_large_as_json_is_refused_and_the_connection_stays() {
    const LINES: u32 = 19_000;
    let d = Daemon::start();
    let mut c = d.client();
    // Every other cell bold, so the styled text is mostly escapes: 100 columns a line.
    let script = format!(
        r#"l=$(printf '\033[1mA\033[0mB%.0s' $(seq 50)); yes "$l" | head -n {LINES}; printf DONE; exec sleep 100"#
    );
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "big".into(),
            argv: Some(vec!["sh".into(), "-c".into(), script]),
            cols: 100,
            rows: 24,
            scrollback_bytes: Some(48 << 20),
            ..Default::default()
        }))
        .unwrap();
    let capture = |c: &mut Client, format, history_rows| {
        c.request::<CaptureReply>(Op::Capture(Capture {
            id: "big".into(),
            format: Some(format),
            history_rows: Some(history_rows),
            unwrap: None,
        }))
    };
    let until = Instant::now() + Duration::from_secs(120);
    while !capture(&mut c, CaptureFormat::Plain, 0).unwrap().text.contains("DONE") {
        assert!(Instant::now() < until, "the program never finished printing");
        std::thread::sleep(Duration::from_millis(100));
    }

    // What a row costs as text and as JSON, from a capture that fits.
    let max = c.welcome.max_frame as usize;
    let sample = capture(&mut c, CaptureFormat::Vt, 1000 - 24).unwrap();
    assert_eq!(sample.rows, 1000);
    let (text_row, json_row) = (sample.text.len() / 1000, frame::json_len(&sample) / 1000);
    assert!(json_row > text_row * 3 / 2, "a styled row grows as JSON: {text_row} B of text, {json_row} B as JSON");

    // Enough rows that the reply is over max_frame while its text is well under it.
    let over = (max / json_row + 500) as u32;
    assert!(over < LINES - 24, "the terminal holds {LINES} lines; the test needs {over}");
    assert!((over as usize + 24) * (text_row + 1) < max - (1 << 20), "the text itself must be under max_frame");
    let err = capture(&mut c, CaptureFormat::Vt, over).expect_err("a reply over max_frame was sent");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    // The connection is still the client's, and a capture that fits arrives whole.
    let _: Empty = c.request(Op::Ping).unwrap();
    let under = (max / json_row - 500) as u32;
    let fits = capture(&mut c, CaptureFormat::Vt, under).unwrap();
    assert_eq!(fits.rows, u64::from(under) + 24);
    assert!(frame::json_len(&fits) <= max - 64, "{} B", frame::json_len(&fits));
    assert!(frame::json_len(&fits) > max * 9 / 10, "the capture that fits is near the limit");

    // (1.7) A grid is checked the same way: a run per cell here, so the whole history is over.
    let grid = |c: &mut Client, history_rows| {
        c.request::<CaptureGridReply>(Op::Capture(Capture {
            id: "big".into(),
            format: Some(CaptureFormat::Grid),
            history_rows: Some(history_rows),
            unwrap: None,
        }))
    };
    // It stops reading once it is over, not after building the whole grid: the message says how
    // far it got.
    let err = grid(&mut c, LINES).expect_err("a grid over max_frame was sent");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    let read: u32 = err
        .to_string()
        .split("the first ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no row count in {err}"));
    assert!(read < LINES / 2, "read {read} of {} rows before refusing: {err}", LINES + 24);
    let _: Empty = c.request(Op::Ping).unwrap();
    let g = grid(&mut c, 100).unwrap();
    assert_eq!((g.rows, g.grid.len()), (124, 124));
    assert_eq!(g.grid[0].runs.len(), 100, "{:?}", g.grid[0]);
}

/// A resize the emulator can't make is an error to whoever asked, and changes nothing: not the
/// size, not the PTY's, not who owns the terminal, and no `size` event goes out. libghostty
/// refuses no size a request may ask for except by running out of memory, so a test hook's size
/// stands in for that (`TEST_RESIZE_FAILS` in owner.rs).
#[cfg(feature = "test-hooks")]
#[test]
fn a_resize_the_emulator_refuses_is_an_error_and_changes_nothing() {
    const REFUSED: (u16, u16) = (4093, 4091);
    let d = Daemon::start();
    let mut a = d.client();
    create(&mut a, "t", &["sh", "-c", "printf READY; exec sleep 100"], 80, 24);
    let sa: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut a, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let size = |c: &mut Client| {
        let l: ListReply = c.request(Op::List).unwrap();
        let t = &l.terminals[0];
        (t.cols, t.rows, t.subscribers)
    };
    let still = (80, 24, SubscriberCounts { own: 1, attach: 1, watch: 0 });

    // `resize`, from the owner.
    let mut b = d.client();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    let err = a
        .request::<Empty>(Op::Resize(Resize { handle: sa.handle, cols: REFUSED.0, rows: REFUSED.1 }))
        .expect_err("a resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert!(err.to_string().contains("4093x4091") && err.to_string().contains("still 80x24"), "{err}");
    assert_eq!(size(&mut a), still);

    // `take` with that size: the owner stays the owner.
    let err = b
        .request::<TakeReply>(Op::Take(Take {
            handle: sb.handle,
            cols: Some(REFUSED.0),
            rows: Some(REFUSED.1),
            ..Default::default()
        }))
        .expect_err("a take whose resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert_eq!(size(&mut a), still);

    // `subscribe` as `own` with that size: no subscription, and the owner stays the owner.
    let mut c = d.client();
    let err = c
        .request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, Some(REFUSED)))
        .expect_err("a subscribe whose resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert_eq!(size(&mut a), still);

    // The owner still owns: its next resize works, and it is the first `size` anyone hears.
    let _: Empty = a.request(Op::Resize(Resize { handle: sa.handle, cols: 90, rows: 20 })).unwrap();
    for (who, c) in [("the owner", &mut a), ("the attached client", &mut b)] {
        let mut seen = Seen::default();
        read_until(c, &mut seen, 10, |s| s.events.iter().any(|e| matches!(e, Event::Size { .. })));
        let sizes: Vec<&Event> = seen.events.iter().filter(|e| matches!(e, Event::Size { .. })).collect();
        assert!(matches!(sizes[0], Event::Size { cols: 90, rows: 20, .. }), "{who} heard {sizes:?}");
        assert!(!seen.events.iter().any(|e| matches!(e, Event::Role { .. })), "{who} heard a role change");
    }
    assert_eq!(size(&mut a), (90, 20, SubscriberCounts { own: 1, attach: 1, watch: 0 }));
}

/// The starter's soft open-file limit doesn't cap a namespace's terminals. Each terminal costs
/// the holder and the brain a few descriptors (the PTY master, its saved screens, the owner's
/// wake), and a shell's soft limit is small where its hard limit is not (256 on macOS, 1024 on
/// Linux): both processes raise their own soft limit at start and say so in the log, and a
/// program still starts with the limit the daemon was started with.
#[test]
fn a_low_open_file_limit_at_start_does_not_cap_the_terminals() {
    use std::os::unix::process::CommandExt;
    const SOFT: libc::rlim_t = 64;
    const TERMINALS: usize = 60;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: getrlimit and setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let mut rl: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
                rl.rlim_cur = SOFT;
                libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
                Ok(())
            });
        }
    });
    let mut c = d.client();
    // Each prints (so each has a screen to save, which the holder keeps), then says its own limit.
    for i in 0..TERMINALS {
        let id = format!("t{i}");
        let r = c.request::<CreateReply>(Op::Create(Create {
            id: id.clone(),
            argv: Some(["sh", "-c", "printf 'LIMIT<%s>' \"$(ulimit -n)\"; exec sleep 100"].map(String::from).to_vec()),
            cols: 40,
            rows: 5,
            ..Default::default()
        }));
        if let Err(e) = r {
            panic!("terminal {i} of {TERMINALS} under a soft limit of {SOFT}: {e}\n{}", d.log());
        }
    }
    let mut subs = Vec::new();
    for i in 0..TERMINALS {
        subs.push(d.client());
        let _ = subscribe(subs.last_mut().unwrap(), &format!("t{i}"), Role::Attach, None);
    }
    // Every one runs, saved its screen, and got the starter's limit back.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        assert_eq!(st.terminals.len(), TERMINALS, "{}", d.log());
        if st.terminals.iter().all(|t| t.saved_seq.is_some_and(|s| s == t.seq && s > 0)) {
            break;
        }
        assert!(Instant::now() < until, "not every terminal saved its screen\n{}", d.log());
        std::thread::sleep(Duration::from_millis(100));
    }
    for i in [0, TERMINALS - 1] {
        let cap: CaptureReply = c
            .request(Op::Capture(Capture { id: format!("t{i}"), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        assert!(cap.text.contains(&format!("LIMIT<{SOFT}>")), "t{i} printed {:?}", cap.text);
    }
    let log = d.log();
    for who in ["holder", "brain"] {
        // Its limit line: not the first "open files" line, which in a brain started with
        // descriptors it shouldn't have (a test harness's own, inherited) is the one naming them.
        let said = log.lines().find(|l| l.contains(who) && l.contains("open files: soft limit"));
        let said = said.unwrap_or_else(|| panic!("the {who} did not log its open-file limit:\n{log}"));
        assert!(said.contains(&format!("soft limit {SOFT} raised to")), "{said}");
    }
    assert!(!log.contains("Too many open files"), "{log}");
}

/// A `create` that fails in the brain after the holder has started its program ends that
/// program. Left held with no owner thread it ran on in no list, kept its PTY, and came back as
/// a terminal nobody had created when the next brain started. A test hook's id stands in for a
/// brain that can't make the owner thread (no descriptor for its wake, no thread to be had).
#[cfg(feature = "test-hooks")]
#[test]
fn a_create_that_fails_after_its_program_started_leaves_no_program() {
    let d = Daemon::start();
    let mut c = d.client();
    // The holder's children: its brain, and every terminal's program.
    let children = |holder: u32| -> Vec<String> {
        let out = std::process::Command::new("pgrep").args(["-P", &holder.to_string()]).output().expect("run pgrep");
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
    };
    let kept = create(&mut c, "kept", &["sleep", "100"], 80, 24);
    assert_eq!(children(d.pid()).len(), 2, "the brain and one program");

    let req = Op::Create(Create {
        id: "g3d-termd-test-no-owner".into(),
        argv: Some(vec!["sleep".into(), "100".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    });
    let err = c.request::<CreateReply>(req).expect_err("a terminal with no owner thread was created");
    assert_eq!(err.code(), Some(code::SPAWN_FAILED), "{err}");
    assert!(err.to_string().contains("its program was hung up"), "{err}");

    // Its program is gone, the other terminal's is not, and only that one is a terminal.
    let until = Instant::now() + Duration::from_secs(5);
    while children(d.pid()).len() != 2 {
        assert!(Instant::now() < until, "the failed create's program still runs: {:?}\n{}", children(d.pid()), d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(children(d.pid()).contains(&kept.pid.to_string()));
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    // And the brain that follows this one finds only that terminal to restore.
    let instance = c.welcome.instance.clone().unwrap();
    unsafe { libc::kill(d.brain_pid() as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    assert!(d.log().contains("1 terminal(s) to restore"), "{}", d.log());
}

/// `resize`'s frames, in the order PROTOCOL.md gives them: every subscriber, the owner too, gets
/// the `size` event (and, when the resize pulled scrollback onto the screen, the repaint at its
/// `seq`) before the owner gets its `REPLY`. `take` answers first
/// (`take_moves_ownership_and_demotes_the_old_owner`).
#[test]
fn a_resize_is_in_the_owners_stream_before_its_reply() {
    let d = Daemon::start();
    let mut c = d.client();
    let script = "i=0; while [ $i -lt 15 ]; do echo line $i; i=$((i+1)); done; printf READY; exec sleep 100";
    create(&mut c, "t", &["sh", "-c", script], 40, 6);
    let s: SubscribeReply = c.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let req = c.send_request(Op::Resize(Resize { handle: s.handle, cols: 60, rows: 12 })).unwrap();
    let mut order = Vec::new();
    let mut size_seq = None;
    while !order.contains(&"reply") {
        let f = c.next_frame().unwrap();
        match f.ty {
            ty::REPLY => {
                let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
                assert!(h.req == req && h.ok, "{h:?}");
                order.push("reply");
            }
            ty::EVENT => {
                if let Event::Size { cols: 60, rows: 12, seq } = serde_json::from_slice(&f.payload).unwrap() {
                    size_seq = Some(seq);
                    order.push("size");
                }
            }
            ty::REPAINT => {
                let (head, _) = frame::parse_repaint(&f.payload).unwrap();
                assert_eq!((head.cols, head.rows), (60, 12));
                assert_eq!(Some(head.seq), size_seq, "the repaint is at the size's seq");
                order.push("repaint");
            }
            _ => {}
        }
    }
    assert_eq!(order, ["size", "repaint", "reply"]);
}

/// Events are for whoever is subscribed when they happen: a bell rung before the first
/// subscriber is heard by nobody and is not kept for it (PROTOCOL.md, "Events"), where the
/// terminal's state (`modes`) is told to every new subscriber. The one after it is heard.
#[test]
fn a_bell_before_the_first_subscriber_is_not_kept_for_it() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", r"printf '\a\aRUNG'; read x; printf '\aAGAIN'; exec sleep 100"], 40, 5);
    // The first bells are rung, and parsed, before anyone subscribes.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let cap: CaptureReply =
            c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None })).unwrap();
        if cap.text.contains("RUNG") {
            break;
        }
        assert!(Instant::now() < until, "the program never rang: {:?}", cap.text);
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.trace.iter().any(|t| t == "modes"));
    c.input(s.handle, b"\r").unwrap();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"AGAIN") && s.events.contains(&Event::Bell));
    let bells = seen.events.iter().filter(|e| **e == Event::Bell).count();
    assert_eq!(bells, 1, "only the bell rung while subscribed: {:?}", seen.trace);
    let at = |what: &str| seen.trace.iter().position(|t| t == what).unwrap();
    assert!(at("modes") < at("bell"), "the state came first, the bell when it rang: {:?}", seen.trace);
}

/// Input termd refuses (`input_full`: the program isn't reading and its input buffer is full)
/// never reaches the program, so it is no part of the terminal's input rate. An `INPUT` is
/// refused with an `error` event, a `key` in its reply.
#[test]
fn input_refused_as_input_full_is_not_counted_in_in_bps() {
    const BUFFER: u64 = 4096;
    let d = Daemon::start_with(&["--idle-exit", "0", "--input-buffer", &BUFFER.to_string()]);
    let mut c = d.client();
    // Raw mode and never reading: the tty's own queue fills, then termd's buffer.
    create(&mut c, "deaf", &["sh", "-c", "stty raw -echo; printf READY; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "deaf", Role::Attach, None);
    let mut seen = Seen::default();
    // On the screen, raw mode set: as output, or in the subscription's repaint when the program
    // printed it before the subscribe (a loaded machine).
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    // The rate is bytes over a window that opens at the terminal's start. Once that is more than
    // a second ago, a rate (bytes a second) can't be more than the bytes taken.
    std::thread::sleep(Duration::from_millis(1200));

    // The `input_full` refusals since the last look. The owner thread answers a capture after
    // every INPUT sent before it, so their `error` events are in by its reply.
    let refusals = |c: &mut Client| -> usize {
        let _: CaptureReply = c
            .request(Op::Capture(Capture { id: "deaf".into(), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        let full = |f: &g3d_wire::Frame| {
            f.ty == ty::EVENT
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { code, .. }) if code == code::INPUT_FULL)
        };
        c.take_backlog().iter().filter(|f| full(f)).count()
    };
    let deaf = |c: &mut Client| {
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        st.terminals.into_iter().find(|t| t.id == "deaf").expect("the terminal is in the status document")
    };

    // Fill it to the byte: a KiB at a time until one is refused, then a byte at a time.
    let kib = [b'x'; 1024];
    let mut taken = 0u64;
    for piece in [&kib[..], &kib[..1]] {
        loop {
            c.input(s.handle, piece).unwrap();
            if refusals(&mut c) == 1 {
                break;
            }
            taken += piece.len() as u64;
            assert!(taken < 1 << 20, "a program that reads nothing took 1 MiB of input");
        }
    }
    assert_eq!(deaf(&mut c).input_queued, BUFFER, "termd's input buffer is full");
    assert!(taken >= BUFFER, "{taken} B taken");

    // Refused from here on: a key in its reply, 2,000 INPUTs of a KiB each by an event.
    let key =
        Op::Key(Key { handle: s.handle, code: "KeyZ".into(), key: "z".into(), text: "z".into(), ..Default::default() });
    let err = c.request::<WrittenReply>(key).expect_err("a key into a full input buffer was taken");
    assert_eq!(err.code(), Some(code::INPUT_FULL), "{err}");
    for _ in 0..2000 {
        c.input(s.handle, &kib).unwrap();
    }
    assert_eq!(refusals(&mut c), 2000, "every INPUT into the full buffer is refused, each with its event");

    // 2 MB refused against a few KiB taken: counted, they would be hundreds of KB a second.
    let until = Instant::now() + Duration::from_secs(10);
    let mut t = deaf(&mut c);
    while t.in_bps == 0 {
        assert!(Instant::now() < until, "the input never showed in the terminal's rate: {t:?}");
        std::thread::sleep(Duration::from_millis(20));
        t = deaf(&mut c);
    }
    assert!(
        t.in_bps <= taken,
        "in_bps is {}: more than the {taken} B the terminal took (refused input counted)",
        t.in_bps
    );
    assert_eq!(t.input_queued, BUFFER);
}

/// A `take` that sets a size reads what the program wrote before it first, also when the owner it
/// takes from was holding the terminal back: bytes waiting in the PTY were written at the old
/// size, and the `size` event's `seq` is where the new size begins (PROTOCOL.md, `resize`).
#[test]
fn a_take_with_a_size_from_a_wedged_owner_reads_the_old_sizes_bytes_first() {
    // A low high mark, so a slow program is held back soon.
    let d = Daemon::start_with(&["--idle-exit", "0", "--block-high", "8192", "--block-low", "1024"]);
    let mut a = stalled_client(&d);
    // Each line says the size the shell believes, which it reads again only at SIGWINCH; about a
    // hundred bytes a line, a few hundred lines a second.
    let script = r#"pad=$(printf '%090d' 0); size=$(stty size); trap 'size=$(stty size)' WINCH
        while :; do echo "SIZE[$size]$pad"; sleep 0.003; done"#;
    create(&mut a, "t", &["sh", "-c", script], 80, 24);
    let _: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    // The owner reads nothing: termd stops reading the PTY, which fills, and the program blocks.
    let mut l = d.client();
    let mut seq_now = || l.request::<ListReply>(Op::List).unwrap().terminals[0].seq;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let s0 = seq_now();
        std::thread::sleep(Duration::from_millis(500));
        if seq_now() == s0 && s0 > 8192 {
            break;
        }
        assert!(Instant::now() < until, "the wedged owner never held the program back");
    }

    let mut b = d.client();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::Raw, Role::Attach, None, None)).unwrap();
    let _: TakeReply =
        b.request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30), ..Default::default() })).unwrap();
    let mut seen = Seen::default();
    for f in b.take_backlog() {
        seen.take(&f);
    }
    read_until(&mut b, &mut seen, 20, |s| contains(&s.output, b"SIZE[30 100]"));
    assert!(seen.gaps.is_empty(), "{:?}", seen.gaps);
    let size_seq = seen
        .events
        .iter()
        .find_map(|e| if let Event::Size { cols: 100, rows: 30, seq } = e { Some(*seq) } else { None })
        .expect("a size event");
    // The taker's OUTPUT began at its subscribe's seq: what it got from the size's seq on.
    let after = &seen.output[(size_seq - sb.seq) as usize..];
    let new_at = after.windows(12).position(|w| w == b"SIZE[30 100]").expect("the new size's lines");
    let old = after[..new_at].windows(11).filter(|w| *w == b"SIZE[24 80]").count();
    assert!(
        old <= 2,
        "{old} lines written at 24x80 came after the size event (seq {size_seq}); the line in flight is all there may be"
    );
    assert!(size_seq > sb.seq, "the PTY held old-size lines to read before the resize");
}

/// A namespace that leaves on purpose says so to every connection (protocol 1.6): `ERROR`
/// `exiting`, after whatever was already on its way (a subscriber's `exit` and `closed`), where a
/// bare close read like a crash. A status follower hears it in its last document instead. `stop`
/// and the holder's `SIGTERM` both, and each says which it was: `daemon.exit_reason` in the
/// follower's document, the same word in the `ERROR`'s message.
#[test]
fn a_namespace_that_leaves_tells_every_connection_it_is_exiting() {
    // How a connection ended: the frames it got on the way, then the error that closed it.
    fn end_of(c: &mut Client) -> (Seen, g3d::client::ClientError) {
        let mut seen = Seen::default();
        loop {
            match c.next_frame() {
                Ok(f) => seen.take(&f),
                Err(e) => return (seen, e),
            }
        }
    }
    for (how, reason) in [("stop", exit_reason::STOP), ("SIGTERM", exit_reason::SIGTERM)] {
        let mut d = Daemon::start();
        let mut idle = d.client();
        let mut sub = d.client();
        create(&mut sub, "t", &["sleep", "100"], 40, 5);
        subscribe(&mut sub, "t", Role::Attach, None);
        let mut follower = d.client();
        let _: StatusFollowReply = follower.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
        // Its first document, before anything leaves: no reason in it.
        let first = loop {
            let f = follower.next_frame().unwrap();
            if f.ty == ty::EVENT
                && f.stream == 0
                && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
            {
                break doc;
            }
        };
        assert!(!first.daemon.exiting && first.daemon.exit_reason.is_none(), "{how}: {:?}", first.daemon.exit_reason);
        let mut asker = d.client();
        if how == "stop" {
            let _: Empty = asker.request(Op::Stop).unwrap();
        } else {
            unsafe { libc::kill(d.pid() as i32, libc::SIGTERM) };
        }

        // A connection that did nothing, the one that asked, and a subscriber: each is told.
        for (who, c) in [("an idle connection", &mut idle), ("the asker", &mut asker), ("a subscriber", &mut sub)] {
            let (seen, err) = end_of(c);
            assert_eq!(err.code(), Some(code::EXITING), "{how}: {who} was closed with {err:?} after {:?}", seen.trace);
            assert!(err.to_string().contains(&format!("({reason})")), "{how}: the message says why: {err}");
            if who == "a subscriber" {
                let n = seen.trace.len();
                assert_eq!(
                    &seen.trace[n - 2..],
                    ["exit", "closed"],
                    "{how}: its terminal ended first: {:?}",
                    seen.trace
                );
            }
        }
        // The follower: its last document, then the close; no ERROR for it.
        let (seen, err) = end_of(&mut follower);
        let last = seen.events.iter().rev().find_map(|e| if let Event::Status(doc) = e { Some(doc) } else { None });
        let last = last.expect("a status document");
        assert!(last.daemon.exiting, "{how}: the follower's last document says exiting");
        assert_eq!(last.daemon.exit_reason.as_deref(), Some(reason), "{how}: and why");
        assert!(err.code().is_none(), "{how}: the follower was closed with {err:?}");
        d.stop();
    }
}

/// `stop` tells every connection as soon as it has answered the one that asked: an idle
/// connection's `ERROR` `exiting` and a follower's last document arrive with the reply, not a
/// fifth of a second after it (the first daemon slept 200 ms between the reply and its exit, to
/// let the reply reach its socket; leaving waits for each connection's last frame itself).
#[test]
fn stop_tells_every_connection_as_soon_as_it_has_replied() {
    // How long after the asker's reply the other two heard, in one run.
    fn gaps() -> (Duration, Duration) {
        let mut d = Daemon::start();
        let mut idle = d.client();
        let mut sub = d.client();
        create(&mut sub, "t", &["sleep", "100"], 40, 5);
        let mut follower = d.client();
        let _: StatusFollowReply = follower.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
        let status = |c: &mut Client| loop {
            let f = c.next_frame().unwrap();
            if f.ty == ty::EVENT
                && f.stream == 0
                && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
            {
                break doc;
            }
        };
        assert!(!status(&mut follower).daemon.exiting);
        let mut asker = d.client();
        let _: Empty = asker.request(Op::Stop).unwrap();
        let replied = Instant::now();
        let err = idle.next_frame().unwrap_err();
        let idle_heard = replied.elapsed();
        assert_eq!(err.code(), Some(code::EXITING), "{err:?}");
        let last = loop {
            let doc = status(&mut follower);
            if doc.daemon.exiting {
                break doc;
            }
        };
        let follower_heard = replied.elapsed();
        assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
        // The asker's own: its reply came first, then the same ERROR.
        assert_eq!(asker.next_frame().unwrap_err().code(), Some(code::EXITING));
        d.stop();
        (idle_heard, follower_heard)
    }
    // The best of three: a busy machine can hold one run's frames up, never by a sleep's 200 ms
    // three times running.
    let runs: Vec<(Duration, Duration)> = (0..3).map(|_| gaps()).collect();
    println!("after stop's reply, (an idle connection, a follower) heard: {runs:?}");
    let prompt = Duration::from_millis(100);
    assert!(
        runs.iter().any(|(idle, follower)| *idle < prompt && *follower < prompt),
        "after stop's reply, an idle connection and a follower heard (three runs): {runs:?}"
    );
}

/// The connection that asks `stop` while it follows the status document hears the end as a
/// follower does: its reply, then its last document, and no `ERROR` (PROTOCOL.md, "A namespace
/// that leaves"). It got the `ERROR` and no document.
#[test]
fn a_follower_that_asks_stop_gets_its_reply_then_its_last_document() {
    let mut d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sleep", "100"], 40, 5);
    let _: StatusFollowReply = c.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
    let _: Empty = c.request(Op::Stop).unwrap();
    let mut last = None;
    let err = loop {
        match c.next_frame() {
            Ok(f) => {
                if f.ty == ty::EVENT
                    && f.stream == 0
                    && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
                {
                    last = Some(doc);
                }
            }
            Err(e) => break e,
        }
    };
    let last = last.expect("a status document after the reply");
    assert!(last.daemon.exiting && last.terminals.is_empty(), "its last document says so");
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
    assert!(err.code().is_none(), "a follower gets no ERROR: {err:?}");
    d.stop();
}

/// A brain with no descriptor to spare refuses a `create` and carries on. Both processes of a
/// namespace raise their soft open-file limit to the hard one, so the hard limit is where a
/// brain runs out; here it is lowered and the brain's table filled with idle connections (one
/// descriptor each). With none free, the PTY the holder hands back for a new terminal has no
/// slot to land in: the kernel closes it as the brain reads the holder's answer (`recvmsg` fails
/// `EMSGSIZE` on macOS, reports the fds truncated on Linux). The brain used to exit on that,
/// taking every connection with it, and the next brain found a terminal nobody had been told of.
/// At each distance from the limit a `create` now either works or fails `spawn_failed`, its
/// program ended, the same brain serving the same connection.
#[cfg(feature = "test-hooks")]
#[test]
fn a_brain_at_its_open_file_limit_refuses_a_create_and_carries_on() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let kept = create(&mut c, "kept", &["sleep", "100"], 80, 24);
    // The holder's children: its brain, and every terminal's program.
    let children = |holder: u32| -> Vec<String> {
        let out = std::process::Command::new("pgrep").args(["-P", &holder.to_string()]).output().expect("run pgrep");
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
    };
    let sleep_100 = |id: &str| {
        Op::Create(Create {
            id: id.into(),
            argv: Some(vec!["sleep".into(), "100".into()]),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
    };
    // After a create, however it went: no program left over, one terminal, the same brain
    // answering on the same connection.
    let unharmed = |c: &mut Client, when: &str| {
        let until = Instant::now() + Duration::from_secs(5);
        while children(d.pid()).len() != 2 {
            assert!(Instant::now() < until, "{when}: programs left: {:?}\n{}", children(d.pid()), d.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(children(d.pid()).contains(&kept.pid.to_string()), "{when}: the terminal that was there ended");
        let l: ListReply = c.request(Op::List).unwrap();
        assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"], "{when}");
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        assert_eq!((st.daemon.brain.pid, st.daemon.brain.generation), (brain, 1), "{when}: the brain restarted");
    };

    // Exactly the lost PTY, on every system: a test hook's id is asked of the holder while every
    // descriptor the brain may have is taken.
    let err =
        c.request::<CreateReply>(sleep_100("g3d-termd-test-full-table")).expect_err("a PTY arrived in a full table");
    assert_eq!(err.code(), Some(code::SPAWN_FAILED), "{err}\n{}", d.log());
    assert!(
        err.to_string().contains(&format!("no descriptor left for the terminal's PTY (open files: limit {HARD})")),
        "the refusal says what ran out: {err}"
    );
    unharmed(&mut c, "the hook's full table");

    // And with no hook: the brain's table filled by what fills it in use, idle connections, until
    // one is refused (`ERROR` `no_descriptors`: the brain's spare descriptor is all that is left).
    let connect = || -> Option<Client> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler").ok()
    };
    let connections =
        |c: &mut Client| c.request::<StatusReply>(Op::Status).expect("the brain answers").status.daemon.connections;
    let settle = |c: &mut Client, want: usize| {
        let until = Instant::now() + Duration::from_secs(10);
        while connections(c) != want as u64 {
            assert!(Instant::now() < until, "the brain holds {} connections, not {want}", connections(c));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut fill = Vec::new();
    while let Some(f) = connect() {
        fill.push(f);
        assert!(fill.len() < HARD as usize, "{} connections under a hard limit of {HARD}", fill.len());
    }
    println!("the brain was full after {} idle connections", fill.len());
    assert!(fill.len() > 8, "the brain was full after {} connections", fill.len());
    settle(&mut c, 1 + fill.len());

    let mut refused = Vec::new();
    for free in 0..=4usize {
        if free > 0 {
            drop(fill.pop());
        }
        settle(&mut c, 1 + fill.len());
        let id = format!("x{free}");
        match c.request::<CreateReply>(sleep_100(&id)) {
            Ok(_) => {
                // Descriptors enough for a whole terminal: end it, so the next round starts as this did.
                let _: Empty = c.request(Op::Kill(Kill { id: id.clone(), signal: None })).unwrap();
                println!("{free} descriptor(s) free: created");
            }
            Err(e) => {
                assert_eq!(e.code(), Some(code::SPAWN_FAILED), "{free} free: {e}\n{}", d.log());
                println!("{free} descriptor(s) free: {e}");
                refused.push(e.to_string());
            }
        }
        unharmed(&mut c, &format!("{free} descriptor(s) free"));
    }
    assert!(!refused.is_empty(), "no create was refused: the brain was never at its limit");

    // And the brain that follows this one finds only that terminal to restore.
    drop(fill);
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    assert!(d.log().contains("1 terminal(s) to restore"), "{}", d.log());
}

/// What `TWO_SCREENS` runs: it prints, waits for a line, and prints again.
const TWO_SCREENS: &str = "echo one; read line; echo two; exec sleep 100";

/// Leaves the holder two saved screens of every terminal (each running `TWO_SCREENS`, subscribed
/// by `c` on `handles`): the most a starting brain is handed for one. The first is saved, a line
/// is typed, the second is saved; `saved_seq` reaching `seq` twice is the proof.
fn two_saved_screens_each(d: &Daemon, c: &mut Client, handles: &[u32]) {
    let all_saved = |c: &mut Client, past: &[u64]| -> Vec<u64> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let mut st = c.request::<StatusReply>(Op::Status).unwrap().status;
            assert_eq!(st.terminals.len(), handles.len(), "{}", d.log());
            st.terminals.sort_by_key(|t| t.handle);
            let saved: Vec<u64> = st.terminals.iter().map(|t| t.saved_seq.unwrap_or(0)).collect();
            if st.terminals.iter().zip(past).all(|(t, p)| t.saved_seq == Some(t.seq) && t.seq > *p) {
                return saved;
            }
            assert!(Instant::now() < until, "not every terminal saved its screen: {saved:?}\n{}", d.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let first = all_saved(c, &vec![0; handles.len()]);
    for h in handles {
        c.input(*h, b"\r").unwrap();
    }
    let second = all_saved(c, &first);
    assert!(first.iter().zip(&second).all(|(a, b)| b > a), "two saves each: {first:?} then {second:?}");
}

/// A holder hands every terminal to its next brain without spending a descriptor on it. It used
/// to `dup` each one it sent (the listener, every PTY, every saved screen), so a brain's restart
/// cost it as many again as it held, and a holder past half its open-file limit died of the first
/// `dup` that failed: its panic aborts, and every shell went with it. Here the limit is lowered
/// until thirty terminals with two saved screens each are past half of it; the brain is killed,
/// and the next one has them all.
#[test]
fn a_holder_past_half_its_open_file_limit_hands_its_terminals_to_the_next_brain() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 176;
    const TERMINALS: usize = 30;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let mut handles = Vec::new();
    let mut pids = Vec::new();
    for i in 0..TERMINALS {
        let id = format!("t{i}");
        pids.push(create(&mut c, &id, &["sh", "-c", TWO_SCREENS], 40, 5).pid);
        let s: SubscribeReply = c.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
        handles.push(s.handle);
    }
    two_saved_screens_each(&d, &mut c, &handles);

    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2), "one restart, not a string of failed ones\n{}", d.log());
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), TERMINALS, "every terminal came to the next brain\n{}", d.log());
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(alive(d.pid()), "the holder died\n{}", d.log());
    assert!(pids.iter().all(|p| alive(*p)), "a shell died with the brain\n{}", d.log());
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st.daemon.brain.last_start.restored.exact as usize, TERMINALS, "each from its newest saved screen");
    assert!(!d.log().contains("panicked"), "{}", d.log());
}

/// Nothing is created in a namespace that is leaving. `stop` ends every terminal before it
/// answers, and a program that ignores `SIGHUP` holds that for the close rule's next step; a
/// `create` from another connection in that time used to start a program the leaving then swept
/// away with no `exit` to anyone. It answers `busy` from the moment the namespace starts leaving,
/// and what was created before that ends like any terminal.
#[test]
fn a_create_while_the_namespace_is_leaving_is_refused() {
    let mut d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "1500"]);
    let mut c = d.client();
    // It ignores the hangup, and so does what it execs: the close rule's SIGTERM ends it, 1.5 s on.
    create(&mut c, "stubborn", &["sh", "-c", "trap '' HUP; echo deaf; exec sleep 100"], 40, 5);
    let until = Instant::now() + Duration::from_secs(10);
    while c.request::<ListReply>(Op::List).unwrap().terminals[0].seq == 0 {
        assert!(Instant::now() < until, "the program never said it had set its trap");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut asker = d.client();
    asker.send_request(Op::Stop).unwrap();
    let asked = Instant::now();
    let (mut made, mut refused) = (Vec::new(), Vec::new());
    let end = loop {
        let id = format!("late{}", made.len() + refused.len());
        let req = Op::Create(Create {
            id,
            argv: Some(vec!["sleep".into(), "100".into()]),
            cols: 40,
            rows: 5,
            ..Default::default()
        });
        match c.request::<CreateReply>(req) {
            // The stop had not been read yet: a terminal like any other, ended with the rest.
            Ok(r) => made.push((r.pid, asked.elapsed())),
            Err(e) if e.code() == Some(code::BUSY) => refused.push(e.to_string()),
            // The namespace has gone. A request written into a closed socket fails as a write:
            // what the daemon said last is still there to read.
            Err(e) if e.code().is_none() => {
                break loop {
                    if let Err(e) = c.next_frame() {
                        break e;
                    }
                };
            }
            Err(e) => break e,
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(end.code(), Some(code::EXITING), "the connection ended with {end:?}");
    assert!(
        asked.elapsed() >= Duration::from_millis(1000),
        "the stubborn program held the stop: {:?}",
        asked.elapsed()
    );
    assert!(
        refused.len() >= 3 && refused[0].contains("leaving"),
        "creates while the terminals were being ended: {} refused, {} made ({made:?})",
        refused.len(),
        made.len()
    );
    // What was made was made before the stop was read, not during it.
    assert!(made.iter().all(|(_, at)| *at < Duration::from_millis(500)), "{made:?}");
    let reply = asker.read_frame().expect("the asker's reply");
    assert_eq!(reply.ty, ty::REPLY, "the asker's stop was answered");
    d.stop();
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(made.iter().all(|(p, _)| !alive(*p)), "a program outlived the namespace: {made:?}");
}

/// A resize reads what the program wrote before it, and no more than a bound. The bytes waiting
/// in the PTY were written at the old size, so a resize reads them first (`resize`, PROTOCOL.md);
/// it used to read until the PTY was empty, which a program that writes as fast as it is read
/// never lets happen: on a `yes`, one resize read 4 MB ahead of itself and answered 72 ms late,
/// another 0 bytes, by how the two were scheduled, and nothing ended it but the program falling
/// behind. Here a wedged owner holds a `yes` still, so where the terminal stood is known; a
/// second connection takes it with a new size, and the `size` event's `seq` says how far the
/// take read first. Several rounds: the old loop overshot in some and not in others.
#[test]
fn a_resize_reads_a_bounded_amount_ahead_of_itself() {
    // What the daemon reads ahead at most (owner.rs, PRE_RESIZE_MAX), and one read more.
    const BOUND: u64 = 256 * 1024 + 64 * 1024;
    let d = Daemon::start();
    let mut l = d.client();
    let mut ahead = Vec::new();
    for round in 0..8 {
        let id = format!("y{round}");
        let mut a = stalled_client(&d);
        create(&mut a, &id, &["yes"], 80, 24);
        let _: SubscribeReply = a.request(sub_req(&id, Mode::Raw, Role::Own, None, None)).unwrap();
        // The owner reads nothing: termd stops reading the PTY, and `yes` blocks.
        let mut seq_now = || {
            let l: ListReply = l.request(Op::List).unwrap();
            l.terminals.iter().find(|t| t.id == id).expect("the terminal").seq
        };
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let s0 = seq_now();
            std::thread::sleep(Duration::from_millis(250));
            if seq_now() == s0 && s0 > 0 {
                break;
            }
            assert!(Instant::now() < until, "the wedged owner never held the program back");
        }
        // Events only: the `size` event carries the seq the resize happened at.
        let mut b = d.client();
        let sb: SubscribeReply = b.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
        let _: TakeReply = b
            .request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30), ..Default::default() }))
            .unwrap();
        let mut seen = Seen::default();
        for f in b.take_backlog() {
            seen.take(&f);
        }
        let size_at = |s: &Seen| {
            s.events
                .iter()
                .find_map(|e| if let Event::Size { cols: 100, rows: 30, seq } = e { Some(*seq) } else { None })
        };
        read_until(&mut b, &mut seen, 10, |s| size_at(s).is_some());
        ahead.push(size_at(&seen).unwrap() - sb.seq);
        let _: Empty = l.request(Op::Kill(Kill { id: id.clone(), signal: None })).unwrap();
    }
    println!("bytes each take read before it resized: {ahead:?}");
    assert!(ahead.iter().all(|n| *n <= BOUND), "a take read more than {BOUND} B ahead of its resize: {ahead:?}");
    // And it did read ahead: the PTY held what `yes` had written when it was stopped.
    assert!(ahead.iter().any(|n| *n > 0), "no take read the bytes waiting in the PTY: {ahead:?}");
}

/// A brain with no descriptor for another connection says so: `ERROR` `no_descriptors`, then the
/// close. It used to say nothing: with its table full `accept` fails, and macOS then drops the
/// connection (its client read end of file, as from a crash) while Linux leaves it waiting in the
/// backlog (its client waited for a `WELCOME` that could not come). The brain keeps one
/// descriptor spare, and gives up its slot for as long as a refusal takes.
#[test]
fn a_brain_with_no_descriptor_for_a_connection_says_so() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let brain = c.welcome.pid.unwrap();
    create(&mut c, "kept", &["sleep", "100"], 80, 24);
    // A connection, welcomed or not within two seconds (a daemon that says nothing is a timeout).
    let attempt = || -> Result<Client, g3d::client::ClientError> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket)?;
        // macOS refuses the option (EINVAL) on a socket its peer has already closed, which a
        // refusal can have done by now; what the peer sent is still there to read, at once.
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler")
    };
    let mut fill = Vec::new();
    let refusal = loop {
        match attempt() {
            Ok(f) => fill.push(f),
            Err(e) => break e,
        }
        assert!(fill.len() < HARD as usize, "{} connections under a hard limit of {HARD}", fill.len());
    };
    assert_eq!(refusal.code(), Some(code::NO_DESCRIPTORS), "the first one too many: {refusal:?}\n{}", d.log());
    assert!(refusal.to_string().contains(&format!("open-file limit is {HARD}")), "{refusal}");
    assert!(fill.len() > 8, "the brain was full after {} connections", fill.len());

    // And every one after it, at once: none dropped, none left waiting, the spare back each time.
    let mut slowest = Duration::ZERO;
    for i in 0..100 {
        let t = Instant::now();
        let e = attempt().err().unwrap_or_else(|| panic!("connection {i} past the limit was welcomed"));
        assert_eq!(e.code(), Some(code::NO_DESCRIPTORS), "connection {i} past the limit: {e:?}\n{}", d.log());
        slowest = slowest.max(t.elapsed());
    }
    println!("{} connections fit; 100 more were each refused within {slowest:?}", fill.len());
    assert!(slowest < Duration::from_secs(1), "a refusal took {slowest:?}");

    // The brain is as it was, and says in its status document what it did.
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!((st.daemon.brain.pid, st.daemon.connections as usize), (brain, 1 + fill.len()));
    let said = st.errors.iter().find(|e| e.code == code::NO_DESCRIPTORS).unwrap_or_else(|| panic!("{:?}", st.errors));
    assert!(said.message.contains("refused"), "{said:?}");

    // One connection closes, and the next is welcomed.
    drop(fill.pop());
    let until = Instant::now() + Duration::from_secs(5);
    while attempt().is_err() {
        assert!(Instant::now() < until, "no connection was welcomed once one had closed\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// No refusal is lost while terminals save their screens. To refuse a connection the brain gives
/// its spare descriptor up for two system calls; an owner thread making a screen's blob in that
/// moment took it, `accept` failed, and on macOS the connection was dropped unanswered (7 to 9 of
/// 4000, with eight terminals saving every 5 ms). The brain's own allocations now wait out those
/// two calls. Every attempt here is answered: the refusal, or a `WELCOME` when a descriptor
/// happened to be free.
#[test]
fn no_refusal_is_lost_while_terminals_save_their_screens() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    const ATTEMPTS: u32 = 4000;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "5"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    // Each prints every few milliseconds, so each has a screen to save at every interval.
    for i in 0..6 {
        create(&mut c, &format!("busy{i}"), &["sh", "-c", "while :; do echo tick; sleep 0.002; done"], 40, 5);
    }
    let attempt = || -> Result<Client, g3d::client::ClientError> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket)?;
        // macOS refuses the option (EINVAL) on a socket its peer has already closed, which a
        // refusal can have done by now; what the peer sent is still there to read, at once.
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler")
    };
    // To the limit: idle connections until one is refused.
    let mut fill = Vec::new();
    loop {
        match attempt() {
            Ok(f) => fill.push(f),
            Err(e) => {
                assert_eq!(
                    e.code(),
                    Some(code::NO_DESCRIPTORS),
                    "after {} connections: {e:?}\n{}",
                    fill.len(),
                    d.log()
                );
                break;
            }
        }
        assert!(fill.len() < HARD as usize);
    }
    let (mut told, mut welcomed, mut lost) = (0u32, 0u32, Vec::new());
    for _ in 0..ATTEMPTS {
        match attempt() {
            Ok(_) => welcomed += 1,
            Err(e) if e.code() == Some(code::NO_DESCRIPTORS) => told += 1,
            Err(e) => lost.push(e.to_string()),
        }
    }
    println!("{ATTEMPTS} connections at the limit: {told} refused, {welcomed} welcomed, {} unanswered", lost.len());
    assert!(
        lost.is_empty(),
        "{} of {ATTEMPTS} got no answer: {:?}\n{}",
        lost.len(),
        &lost[..lost.len().min(3)],
        d.log()
    );
    assert!(told > ATTEMPTS / 20, "the brain was not at its limit: {told} refused, {welcomed} welcomed");
}

/// A namespace holds no more terminals than its next brain could take back. A brain that starts
/// with a namespace's terminals holds more for each than one that has settled: the PTY, the two
/// saved screens the holder hands over with it until its owner thread has restored from one, and
/// that thread's wake (five descriptors where a settled terminal is three, on macOS; four where
/// it is two, on Linux). A namespace grown to what a settled brain could hold did not come back
/// from a crash or an upgrade: owner threads found no descriptor for their wakes and their
/// programs were hung up. `create` now answers `too_many`, with the arithmetic, where the next
/// start would stop fitting. Here the limit is lowered, terminals are made until one is refused,
/// each is given its two saved screens, and the brain is killed: the next takes all of them back.
#[test]
fn a_namespace_holds_no_more_terminals_than_its_next_brain_can_take_back() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 96;
    let per_terminal = if cfg!(target_os = "linux") { 4 } else { 5 };
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let two_screens = |id: &str| {
        Op::Create(Create {
            id: id.into(),
            argv: Some(["sh", "-c", TWO_SCREENS].map(String::from).to_vec()),
            cols: 40,
            rows: 5,
            ..Default::default()
        })
    };
    let (mut pids, mut handles) = (Vec::new(), Vec::new());
    let refusal = loop {
        let id = format!("t{}", pids.len());
        match c.request::<CreateReply>(two_screens(&id)) {
            Ok(r) => {
                pids.push(r.pid);
                let s: SubscribeReply = c.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
                handles.push(s.handle);
            }
            Err(e) => break e,
        }
        assert!(pids.len() < HARD as usize, "{} terminals under a hard limit of {HARD}", pids.len());
    };
    let most = pids.len();
    println!("under a limit of {HARD}: {most} terminals, then: {refusal}");
    assert_eq!(refusal.code(), Some(code::TOO_MANY), "{refusal}\n{}", d.log());
    let said = refusal.to_string();
    for part in [
        format!("holds {most} terminal(s) and can hold {most}"),
        format!("needs {per_terminal} descriptors for each"),
        format!("open-file limit is {HARD}"),
    ] {
        assert!(said.contains(&part), "the refusal has the arithmetic ({part:?}): {said}");
    }
    // Refused by count, not by running out: the brain had descriptors to spare for more.
    assert!(most as u64 * per_terminal < HARD && most >= 8, "{most} terminals");
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert!(st.errors.iter().any(|e| e.code == code::TOO_MANY), "{:?}", st.errors);

    two_saved_screens_each(&d, &mut c, &handles);

    // The next brain takes every one of them back: none hung up for want of a descriptor.
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2), "one restart, not a string of failed ones\n{}", d.log());
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), most, "every terminal came to the next brain\n{}", d.log());
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(pids.iter().all(|p| alive(*p)), "a program was ended by the restart\n{}", d.log());
    let log = d.log();
    assert!(!log.contains("could not be restored") && !log.contains("hanging up"), "{log}");
    // And it holds the line too: one more is still one too many, and one fewer makes room for one.
    let again = c.request::<CreateReply>(two_screens("one-more")).expect_err("one more than the next start can take");
    assert_eq!(again.code(), Some(code::TOO_MANY), "{again}");
    let _: Empty = c.request(Op::Kill(Kill { id: "t0".into(), signal: None })).unwrap();
    let _: CreateReply = c.request(two_screens("in-its-place")).expect("a terminal in the place of the one that ended");
}

// ============================================================================
// Protocol 1.9: if_vacant, timerless transient leases, release, viewport, sync
// ============================================================================

fn term_size(c: &mut Client, id: &str) -> (u16, u16) {
    let l: ListReply = c.request(Op::List).unwrap();
    let t = l.terminals.iter().find(|t| t.id == id).unwrap_or_else(|| panic!("no terminal {id}"));
    (t.cols, t.rows)
}

fn sub_1_9(id: &str, mode: Mode, role: Role, flow: Option<Flow>, size: Option<(u16, u16)>) -> Subscribe {
    Subscribe {
        id: id.into(),
        mode,
        role,
        history_rows: None,
        flow,
        cols: size.map(|s| s.0),
        rows: size.map(|s| s.1),
        if_vacant: None,
        transient: None,
        lease: None,
        viewport: None,
        state_events: None,
        suspended: None,
        last_created_at: None,
        pace_hz: None,
    }
}

fn wire_err(e: g3d::ClientError) -> WireError {
    match e {
        g3d::ClientError::Wire(w) => w,
        other => panic!("expected ClientError::Wire, got {other:?}"),
    }
}

/// Waits on `status_follow` events (no sleep/poll loops) until `pred` matches a status document.
fn wait_status(f: &mut Client, mut pred: impl FnMut(&Status) -> bool) -> Status {
    f.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    loop {
        let frame = f.next_frame().unwrap();
        if frame.ty == ty::EVENT
            && frame.stream == 0
            && let Event::Status(doc) = serde_json::from_slice::<Event>(&frame.payload).unwrap()
            && pred(&doc)
        {
            return *doc;
        }
    }
}

fn follow_status(d: &Daemon) -> Client {
    let mut f = d.client();
    let _: StatusFollowReply = f.request(Op::StatusFollow(StatusFollow { interval_ms: Some(20) })).unwrap();
    f
}

/// (1.9) `if_vacant: true` on `subscribe` (as `own`) and `take` is evaluated before `set_size`:
/// when another connection owns the terminal it refuses with `code::OWNED` and `error.owner`
/// without touching the PTY size (even if the requested size would fail `too_large`). A caller
/// already owning passes `if_vacant: true`, and vacant terminals accept it.
#[test]
fn protocol_1_9_if_vacant_checks_before_resize_and_reports_owner() {
    const REFUSED: (u16, u16) = (4093, 4091);
    let d = Daemon::start();
    let mut a = Client::connect(&d.socket, "wall-durable/1.0").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    assert_eq!(a.welcome.proto, PROTO);
    for feat in ["take_if_vacant", "release", "transient_take", "lease_recall", "viewport", "sync"] {
        assert!(a.welcome.features.iter().any(|f| f == feat), "missing feature {feat}: {:?}", a.welcome.features);
    }

    create(&mut a, "t", &["sleep", "100"], 120, 40);

    // Invalid 1.9 option combinations return bad_request before touching anything.
    let mut bad = sub_1_9("t", Mode::None, Role::Attach, None, None);
    bad.if_vacant = Some(true);
    assert_eq!(a.request::<SubscribeReply>(Op::Subscribe(bad)).unwrap_err().code(), Some(code::BAD_REQUEST));
    let mut bad2 = sub_1_9("t", Mode::None, Role::Own, None, None);
    bad2.lease = Some("deadbeef".into());
    assert_eq!(a.request::<SubscribeReply>(Op::Subscribe(bad2)).unwrap_err().code(), Some(code::BAD_REQUEST));

    // Vacant terminal: subscribe as own with if_vacant succeeds.
    let mut sa_req = sub_1_9("t", Mode::None, Role::Own, None, Some((127, 40)));
    sa_req.if_vacant = Some(true);
    let sa: SubscribeReply = a.request(Op::Subscribe(sa_req)).unwrap();
    assert_eq!((sa.cols, sa.rows, sa.transient, sa.generation), (127, 40, Some(false), Some(1)));
    assert_eq!(sa.lease, None);

    // Learn A's conn id from status.
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let a_conn = st.terminals[0].subscribers[0].conn;

    // Another client subscribing as own with if_vacant: refused `owned` + OwnerInfo, size untouched.
    let mut b = Client::connect(&d.socket, "viewer-b/1.0").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut sb_own = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    sb_own.if_vacant = Some(true);
    let err = wire_err(b.request::<SubscribeReply>(Op::Subscribe(sb_own)).unwrap_err());
    assert_eq!(err.code, code::OWNED);
    assert_eq!(err.owner, Some(OwnerInfo { conn: a_conn, client: "wall-durable/1.0".into(), transient: false }));
    assert_eq!(term_size(&mut a, "t"), (127, 40));

    // Even with TEST_RESIZE_FAILS, if_vacant runs BEFORE set_size, returning `owned`, not `too_large`.
    let mut sb_refused = sub_1_9("t", Mode::None, Role::Own, None, Some(REFUSED));
    sb_refused.if_vacant = Some(true);
    let err = wire_err(b.request::<SubscribeReply>(Op::Subscribe(sb_refused)).unwrap_err());
    assert_eq!(err.code, code::OWNED, "if_vacant must run before set_size: {err}");
    assert_eq!(term_size(&mut a, "t"), (127, 40));

    // B subscribes as attach and tries `take { if_vacant: true }` with normal size and REFUSED size.
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    for (c, r) in [(48, 28), REFUSED] {
        let err = wire_err(
            b.request::<TakeReply>(Op::Take(Take {
                handle: sb.handle,
                cols: Some(c),
                rows: Some(r),
                if_vacant: Some(true),
                ..Default::default()
            }))
            .unwrap_err(),
        );
        assert_eq!(err.code, code::OWNED);
        assert_eq!(err.owner, Some(OwnerInfo { conn: a_conn, client: "wall-durable/1.0".into(), transient: false }));
        assert_eq!(term_size(&mut a, "t"), (127, 40));
    }

    // Current durable owner passes `if_vacant: true` on `take` (durable self-take).
    let r: TakeReply = a
        .request(Op::Take(Take {
            handle: sa.handle,
            cols: Some(130),
            rows: Some(42),
            if_vacant: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!((r.role, r.cols, r.rows, r.transient, r.lease), (Role::Own, Some(130), Some(42), Some(false), None));
    assert_eq!(term_size(&mut a, "t"), (130, 42));

    // B force-takes transiently; now C's `if_vacant` reports `transient: true` and B's client.
    let tk_b: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_b.transient, Some(true));
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let b_conn = st.terminals[0].subscribers.iter().find(|s| s.role == Role::Own).unwrap().conn;
    let mut c = Client::connect(&d.socket, "viewer-c/1.0").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut sc_req = sub_1_9("t", Mode::None, Role::Own, None, Some((90, 30)));
    sc_req.if_vacant = Some(true);
    let err = wire_err(c.request::<SubscribeReply>(Op::Subscribe(sc_req)).unwrap_err());
    assert_eq!(err.code, code::OWNED);
    assert_eq!(err.owner, Some(OwnerInfo { conn: b_conn, client: "viewer-b/1.0".into(), transient: true }));
    assert_eq!(term_size(&mut a, "t"), (48, 28));

    // B (already owning transiently) passes `if_vacant: true` on transient self re-take.
    let tk_b2: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(30),
            if_vacant: Some(true),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_b2.lease, tk_b.lease);
    assert_eq!(term_size(&mut a, "t"), (50, 30));
}

/// (1.9) Transient lease lifecycle + `release` (transient & durable) + `prior_owner` reinstatement
/// with its original `want_flow` (`block` and `lossy`) + durable disconnect never restoring.
#[test]
fn protocol_1_9_transient_lease_release_and_prior_owner_reinstatement() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--status-min-interval-ms", "20", "--status-interval-ms", "20"]);
    let mut sf = follow_status(&d);
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    create(&mut a, "t", &["sleep", "100"], 127, 40);

    // Durable owner A with default flow (`want_flow: None` -> `Flow::Block`).
    let sa = subscribe(&mut a, "t", Role::Own, None);
    let mut b = Client::connect(&d.socket, "phone-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let sb = subscribe(&mut b, "t", Role::Attach, None);

    // Non-owner cannot release.
    assert_eq!(
        b.request::<ReleaseReply>(Op::Release(Release { handle: sb.handle, restore: None })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    // B takes transient lease at 48x28.
    let tk: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        (tk.role, tk.cols, tk.rows, tk.transient, tk.generation),
        (Role::Own, Some(48), Some(28), Some(true), Some(1))
    );
    let token = tk.lease.expect("transient take returns hex lease token");
    assert_eq!(token.len(), 32);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));

    // A hears `role: attach` before `size: 48x28`, and status shows A demoted to lossy.
    let mut a_seen = Seen::default();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Attach, reason: None }).unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. })).unwrap();
    assert!(r_pos < s_pos, "demoted owner hears role before size: {:?}", a_seen.events);
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let sub_a = st.terminals[0].subscribers.iter().find(|s| s.client == "wall-a").unwrap();
    assert_eq!((sub_a.role, sub_a.flow), (Role::Attach, Flow::Lossy));

    // Invalid restore size on release -> bad_request, nothing changed.
    assert_eq!(
        b.request::<ReleaseReply>(Op::Release(Release {
            handle: sb.handle,
            restore: Some(Size { cols: 0, rows: 24 })
        }))
        .unwrap_err()
        .code(),
        Some(code::BAD_REQUEST)
    );

    // B calls `release`: B gets REPLY (role: attach, 127x40) then `size`; A gets `role: own` then `size`.
    let rel_req = b.send_request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    let mut b_order = Vec::new();
    while !(b_order.contains(&"reply") && b_order.contains(&"size")) {
        let f = b.next_frame().unwrap();
        match f.ty {
            ty::REPLY => {
                let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(h.req, rel_req);
                let rep: ReleaseReply = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!((rep.role, rep.cols, rep.rows), (Role::Attach, 127, 40));
                assert!(rep.owner_seq.is_some());
                b_order.push("reply");
            }
            ty::EVENT => {
                if let Event::Size { cols: 127, rows: 40, .. } = serde_json::from_slice(&f.payload).unwrap() {
                    b_order.push("size");
                }
            }
            _ => {}
        }
    }
    assert_eq!(b_order, ["reply", "size"]);

    a_seen.events.clear();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 127, rows: 40, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Own, reason: None }).unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 127, rows: 40, .. })).unwrap();
    assert!(r_pos < s_pos, "reinstated prior_owner hears role(own) before size: {:?}", a_seen.events);

    // A's original `want_flow` (None -> Block) is restored, and B is demoted to Attach/Lossy.
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let sub_a = st.terminals[0].subscribers.iter().find(|s| s.client == "wall-a").unwrap();
    let sub_b = st.terminals[0].subscribers.iter().find(|s| s.client == "phone-b").unwrap();
    assert_eq!((sub_a.role, sub_a.flow), (Role::Own, Flow::Block));
    assert_eq!((sub_b.role, sub_b.flow), (Role::Attach, Flow::Lossy));

    // Intentional `release` cleared `last_lease`: B trying to recall with `if_vacant: true` is refused `owned`.
    let err = wire_err(
        b.request::<TakeReply>(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some(token),
            recall: None,
        }))
        .unwrap_err(),
    );
    assert_eq!(err.code, code::OWNED);

    // Durable `release` without `restore` keeps size and leaves ownership vacant.
    let rel_a: ReleaseReply = a.request(Op::Release(Release { handle: sa.handle, restore: None })).unwrap();
    assert_eq!((rel_a.role, rel_a.cols, rel_a.rows), (Role::Attach, 127, 40));
    assert!(rel_a.owner_seq.is_some());
    let l: ListReply = a.request(Op::List).unwrap();
    assert_eq!(l.terminals[0].subscribers.own, 0);

    // Durable owner with explicit `flow: Some(Flow::Lossy)` keeps `Lossy` after transient reinstatement.
    let mut c = Client::connect(&d.socket, "wall-lossy").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let sc = subscribe(&mut c, "t", Role::Own, Some(Flow::Lossy));
    let _: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(60),
            rows: Some(20),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let _: ReleaseReply = b.request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    let sub_c = st.terminals[0].subscribers.iter().find(|s| s.client == "wall-lossy").unwrap();
    assert_eq!((sub_c.role, sub_c.flow), (Role::Own, Flow::Lossy));

    // Durable `release` WITH explicit `restore` resizes and leaves vacant.
    let rel_c: ReleaseReply =
        c.request(Op::Release(Release { handle: sc.handle, restore: Some(Size { cols: 100, rows: 30 }) })).unwrap();
    assert_eq!((rel_c.role, rel_c.cols, rel_c.rows), (Role::Attach, 100, 30));
    assert!(rel_c.owner_seq.is_some());
    assert_eq!(term_size(&mut a, "t"), (100, 30));

    // Durable `Detach` never restores size.
    let _: TakeReply =
        c.request(Op::Take(Take { handle: sc.handle, cols: Some(90), rows: Some(25), ..Default::default() })).unwrap();
    drop(c);
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| t.id == "t" && t.subscribers.iter().all(|s| s.role != Role::Own))
    });
    assert_eq!(term_size(&mut a, "t"), (90, 25), "durable detach must not restore size");
}

/// Helper process for `protocol_1_9_transient_lease_sigkill_eof_restore_and_same_gen_recall`.
/// In an ordinary `cargo test` run it returns immediately.
#[test]
fn sigkill_lease_helper() {
    let Ok(sock) = std::env::var("G3D_TEST_LEASE_SOCK") else { return };
    use std::io::{Read, Write};
    let mut c = Client::connect(std::path::Path::new(&sock), "sigkill-lessee").unwrap();
    let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    req.transient = Some(true);
    let rep: SubscribeReply = c.request(Op::Subscribe(req)).unwrap();
    println!("\nLEASE={}", rep.lease.expect("lease token"));
    std::io::stdout().flush().unwrap();
    // Hold the socket open until parent SIGKILLs us.
    let mut b = [0u8; 1];
    let _ = std::io::stdin().read(&mut b);
}

/// (1.9) `SIGKILL` of a process holding a transient lease (and `Unsubscribe`) restores
/// `pre_lease_size` and reinstates `prior_owner` immediately (0 ms, no timer), and saves an inert
/// `last_lease` recall token that passes `if_vacant: true` in the same generation even after
/// automatic EOF reinstatement.
#[test]
fn protocol_1_9_transient_lease_sigkill_eof_restore_and_same_gen_recall() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "desktop-wall").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    create(&mut wall, "t", &["sleep", "100"], 120, 35);
    let _sw = subscribe(&mut wall, "t", Role::Own, None);

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Spawn a separate process that takes a transient lease at 48x28, then SIGKILL it.
    let exe = std::env::current_exe().unwrap();
    let mut child = KillOnDrop(
        Command::new(exe)
            .args(["--exact", "sigkill_lease_helper", "--nocapture", "--test-threads=1"])
            .env("G3D_TEST_LEASE_SOCK", &d.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(child.0.stdout.take().unwrap());
    let token = loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "helper exited before printing LEASE=");
        if let Some((_, tok)) = line.trim().split_once("LEASE=") {
            break tok.to_owned();
        }
    };

    // Wall observed demotion + 48x28.
    let mut w_seen = Seen::default();
    read_until(&mut wall, &mut w_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    assert!(w_seen.events.contains(&Event::Role { role: Role::Attach, reason: None }));
    assert_eq!(term_size(&mut wall, "t"), (48, 28));

    // SIGKILL the lessee process: kernel closes its socket -> immediate EOF restore.
    child.0.kill().unwrap();
    let _ = child.0.wait().unwrap();

    w_seen.events.clear();
    read_until(&mut wall, &mut w_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let r_pos = w_seen.events.iter().position(|e| *e == Event::Role { role: Role::Own, reason: None }).unwrap();
    let s_pos = w_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(r_pos < s_pos);
    assert_eq!(term_size(&mut wall, "t"), (120, 35));

    // Same-generation reconnect with `lease` token + `if_vacant: true` passes even though `wall`
    // was automatically reinstated, preserving the original token and pre_lease_size (120x35).
    let mut reconn = Client::connect(&d.socket, "phone-reconn").unwrap();
    reconn.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let sr = subscribe(&mut reconn, "t", Role::Attach, None);
    let tk: TakeReply = reconn
        .request(Op::Take(Take {
            handle: sr.handle,
            cols: Some(52),
            rows: Some(22),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some(token.clone()),
            recall: None,
        }))
        .unwrap();
    assert_eq!(tk.lease.as_deref(), Some(token.as_str()));
    assert_eq!((tk.cols, tk.rows, tk.transient, tk.generation), (Some(52), Some(22), Some(true), Some(1)));

    // `Unsubscribe` also restores immediately and saves `last_lease`.
    w_seen.events.clear();
    let _: Empty = reconn.request(Op::Unsubscribe(HandleOnly { handle: sr.handle })).unwrap();
    read_until(&mut wall, &mut w_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    assert!(w_seen.events.contains(&Event::Role { role: Role::Own, reason: None }));

    // Recall via direct `subscribe { role: own, if_vacant: true, transient: true, lease }` works too.
    let mut sub_recall = sub_1_9("t", Mode::None, Role::Own, None, Some((46, 26)));
    sub_recall.if_vacant = Some(true);
    sub_recall.transient = Some(true);
    sub_recall.lease = Some(token.clone());
    let sr2: SubscribeReply = reconn.request(Op::Subscribe(sub_recall)).unwrap();
    assert_eq!(sr2.lease.as_deref(), Some(token.as_str()));
    assert_eq!((sr2.cols, sr2.rows), (46, 26));

    // Explicit `release` restores 120x35, reinstates wall, and clears `last_lease`.
    let rel: ReleaseReply = reconn.request(Op::Release(Release { handle: sr2.handle, restore: None })).unwrap();
    assert_eq!((rel.role, rel.cols, rel.rows), (Role::Attach, 120, 35));
    assert!(rel.owner_seq.is_some());
    let err = wire_err(
        reconn
            .request::<TakeReply>(Op::Take(Take {
                handle: sr2.handle,
                cols: Some(46),
                rows: Some(26),
                if_vacant: Some(true),
                transient: Some(true),
                lease: Some(token),
                recall: None,
            }))
            .unwrap_err(),
    );
    assert_eq!(err.code, code::OWNED);
}

/// (1.9) Every invalidation cause clears `last_lease`: explicit `take` (durable & new transient),
/// explicit `subscribe` as `own`, explicit `resize`, explicit `release`, terminal close, and
/// brain `upgrade` (`generation` G -> G+1, which also restores `pre_lease_size` at the cut).
#[test]
fn protocol_1_9_last_lease_invalidation_matrix() {
    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let instance = wall.welcome.instance.clone().unwrap();
    create(&mut wall, "t", &["sleep", "100"], 110, 32);
    let sw = subscribe(&mut wall, "t", Role::Own, None);

    // Helper: take a transient lease on a fresh client, unsubscribe to save `last_lease`, return token.
    let take_and_drop = |d: &Daemon, wall: &mut Client, cols: u16, rows: u16| -> String {
        let mut p = d.client();
        let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((cols, rows)));
        req.transient = Some(true);
        let rep: SubscribeReply = p.request(Op::Subscribe(req)).unwrap();
        let tok = rep.lease.unwrap();
        let _: Empty = p.request(Op::Unsubscribe(HandleOnly { handle: rep.handle })).unwrap();
        // Wait for wall to be reinstated so ordering is deterministic.
        let mut seen = Seen::default();
        read_until(wall, &mut seen, 5, |s| s.events.contains(&Event::Role { role: Role::Own, reason: None }));
        tok
    };
    let assert_recall_owned = |d: &Daemon, tok: &str| {
        let mut c = d.client();
        let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
        req.if_vacant = Some(true);
        req.transient = Some(true);
        req.lease = Some(tok.to_owned());
        assert_eq!(c.request::<SubscribeReply>(Op::Subscribe(req)).unwrap_err().code(), Some(code::OWNED));
    };

    // 1. Invalidation by explicit `take` (durable, even by the reinstated owner).
    let tok = take_and_drop(&d, &mut wall, 48, 28);
    let _: TakeReply = wall.request(Op::Take(Take { handle: sw.handle, ..Default::default() })).unwrap();
    assert_recall_owned(&d, &tok);

    // 2. Invalidation by explicit `resize` (reinstated owner resizes).
    let tok = take_and_drop(&d, &mut wall, 48, 28);
    let _: Empty = wall.request(Op::Resize(Resize { handle: sw.handle, cols: 112, rows: 34 })).unwrap();
    assert_recall_owned(&d, &tok);

    // 3. Invalidation by explicit `subscribe { role: Own }` (durable AND non-recall transient).
    let tok = take_and_drop(&d, &mut wall, 48, 28);
    let mut tr_other = d.client();
    let mut tr_sub = sub_1_9("t", Mode::None, Role::Own, None, Some((64, 24)));
    tr_sub.transient = Some(true);
    let str_rep: SubscribeReply = tr_other.request(Op::Subscribe(tr_sub)).unwrap();
    assert_recall_owned(&d, &tok);
    let _: ReleaseReply = tr_other.request(Op::Release(Release { handle: str_rep.handle, restore: None })).unwrap();
    drop(tr_other);

    let tok = take_and_drop(&d, &mut wall, 48, 28);
    let mut other = d.client();
    let so: SubscribeReply = other.request(sub_req("t", Mode::None, Role::Own, None, Some((100, 30)))).unwrap();
    assert_recall_owned(&d, &tok);

    // 3b. Invalidation by explicit non-recall transient `take` by another subscriber.
    let tok = take_and_drop(&d, &mut other, 48, 28);
    let mut taker = d.client();
    let staker = subscribe(&mut taker, "t", Role::Attach, None);
    let _: TakeReply = taker
        .request(Op::Take(Take {
            handle: staker.handle,
            cols: Some(54),
            rows: Some(26),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_recall_owned(&d, &tok);
    let _: ReleaseReply = taker.request(Op::Release(Release { handle: staker.handle, restore: None })).unwrap();
    drop(taker);

    // 4. Invalidation by explicit `release` (reinstated owner releases -> terminal vacant at 100x30).
    //    Reconnecting with stale `tok` does NOT recall: gets a NEW token and pre_lease_size = 100x30.
    let tok = take_and_drop(&d, &mut other, 48, 28);
    let _: ReleaseReply = other.request(Op::Release(Release { handle: so.handle, restore: None })).unwrap();
    let mut stale = d.client();
    let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((50, 25)));
    req.if_vacant = Some(true);
    req.transient = Some(true);
    req.lease = Some(tok.clone());
    let rep: SubscribeReply = stale.request(Op::Subscribe(req)).unwrap();
    assert_ne!(rep.lease.as_deref(), Some(tok.as_str()), "stale token must mint a fresh lease, not recall");
    let rel: ReleaseReply = stale.request(Op::Release(Release { handle: rep.handle, restore: None })).unwrap();
    assert_eq!((rel.cols, rel.rows), (100, 30));
    drop(stale);
    drop(other);

    // 5. Invalidation by terminal close + recreate with the same id.
    let _: TakeReply = wall
        .request(Op::Take(Take { handle: sw.handle, cols: Some(110), rows: Some(32), ..Default::default() }))
        .unwrap();
    let tok = take_and_drop(&d, &mut wall, 48, 28);
    let _: Empty = wall.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
    create(&mut wall, "t", &["sleep", "100"], 110, 32);
    let _sw2 = subscribe(&mut wall, "t", Role::Own, None);
    assert_recall_owned(&d, &tok);

    // 6. Brain `upgrade` (generation 1 -> 2): active transient lease restores `pre_lease_size`
    //    (110x32) at the cut without blob format changes, and generation 2 cannot recall old lease.
    let mut lessee = d.client();
    let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    req.transient = Some(true);
    let rep: SubscribeReply = lessee.request(Op::Subscribe(req)).unwrap();
    let upg_tok = rep.lease.unwrap();
    assert_eq!(term_size(&mut wall, "t"), (48, 28));

    let upg: UpgradeReply = wall.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    // Wait for `ERROR restart` on wall (event-driven: cut + commit finished).
    loop {
        match wall.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart, got {e}"),
        }
    }
    drop(wall);
    drop(lessee);

    let mut after = d.reconnect(&instance);
    assert_eq!(after.welcome.generation, Some(2));
    assert_eq!(term_size(&mut after, "t"), (110, 32), "upgrade cut must restore pre_lease_size before handoff");

    // In generation 2, presenting `upg_tok` does NOT recall: with another owner, `if_vacant` refuses `owned`.
    let _sa = subscribe(&mut after, "t", Role::Own, None);
    assert_recall_owned(&d, &upg_tok);
}

/// (1.9) Chained transient takes preserve original `pre_lease_size` & durable `prior_owner`;
/// self-resize/re-take keeps lease state; durable owner transient take is `bad_request`;
/// prior owner taking transiently doesn't self-reinstate; self-promotion to durable clears lease.
#[test]
fn protocol_1_9_chained_transients_self_resize_and_durable_guard() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--status-min-interval-ms", "20", "--status-interval-ms", "20"]);
    let mut sf = follow_status(&d);
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    create(&mut a, "t", &["sleep", "100"], 120, 36);
    let sa = subscribe(&mut a, "t", Role::Own, None);

    // Durable owner calling `take { transient: true }` -> `bad_request`, size untouched.
    assert_eq!(
        a.request::<TakeReply>(Op::Take(Take {
            handle: sa.handle,
            cols: Some(40),
            rows: Some(20),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap_err()
        .code(),
        Some(code::BAD_REQUEST)
    );
    assert_eq!(term_size(&mut a, "t"), (120, 36));

    // B takes transiently (50x25), then C displaces B transiently (42x22): inherits 120x36 & A.
    let mut b = d.client();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    let tk_b: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(25),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let mut c = d.client();
    let sc = subscribe(&mut c, "t", Role::Attach, None);
    let tk_c: TakeReply = c
        .request(Op::Take(Take {
            handle: sc.handle,
            cols: Some(42),
            rows: Some(22),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_ne!(tk_c.lease, tk_b.lease);

    // B hears demotion (`role: attach`).
    let mut b_seen = Seen::default();
    read_until(&mut b, &mut b_seen, 5, |s| s.events.contains(&Event::Role { role: Role::Attach, reason: None }));

    // C self-resizes via `resize` AND self re-takes transiently: keeps token, 120x36, and prior_owner A.
    let _: Empty = c.request(Op::Resize(Resize { handle: sc.handle, cols: 44, rows: 24 })).unwrap();
    let tk_c2: TakeReply = c
        .request(Op::Take(Take {
            handle: sc.handle,
            cols: Some(46),
            rows: Some(26),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_c2.lease, tk_c.lease);

    // C releases -> restores original 120x36 and reinstates original durable owner A (not B!).
    let mut a_seen = Seen::default();
    let rel: ReleaseReply = c.request(Op::Release(Release { handle: sc.handle, restore: None })).unwrap();
    assert_eq!((rel.role, rel.cols, rel.rows), (Role::Attach, 120, 36));
    assert!(rel.owner_seq.is_some());
    read_until(&mut a, &mut a_seen, 5, |s| s.events.contains(&Event::Role { role: Role::Own, reason: None }));

    // Edge case: A (original durable owner) takes transiently while B holds transient lease ->
    // A must NOT reinstate itself on its own `release`; ownership becomes vacant at 120x36.
    let _: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(25),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let _: TakeReply = a
        .request(Op::Take(Take {
            handle: sa.handle,
            cols: Some(60),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let rel_a: ReleaseReply = a.request(Op::Release(Release { handle: sa.handle, restore: None })).unwrap();
    assert_eq!((rel_a.role, rel_a.cols, rel_a.rows), (Role::Attach, 120, 36));
    assert!(rel_a.owner_seq.is_some());
    assert_eq!(a.request::<ListReply>(Op::List).unwrap().terminals[0].subscribers.own, 0);

    // Transient lessee promoting itself to durable clears the lease: subsequent Detach does not restore.
    let _: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(70),
            rows: Some(24),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let promo: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(72),
            rows: Some(25),
            transient: Some(false),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!((promo.transient, promo.lease), (Some(false), None));
    drop(b);
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| t.id == "t" && t.subscribers.iter().all(|s| s.role != Role::Own))
    });
    assert_eq!(term_size(&mut a, "t"), (72, 25));
}

/// (1.9) Restore failure (`too_large`): on explicit `release`, caller keeps ownership and gets
/// `ok: false, too_large`; on `Detach`, lease is dropped, `prior_owner` is reinstated at the
/// current size, and `restore_failed` is recorded in `status.errors`.
#[cfg(feature = "test-hooks")]
#[test]
fn protocol_1_9_restore_failure_too_large_on_release_and_detach() {
    let d = Daemon::start_env(&["--idle-exit", "0"], &[("G3D_TERMD_TEST_RESIZE_FAIL_FILE", "fail-resize")]);
    let fail_file = d.dir.join("fail-resize");
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    create(&mut a, "t", &["sleep", "100"], 80, 24);
    let sa = subscribe(&mut a, "t", Role::Own, None);

    let mut b = Client::connect(&d.socket, "phone-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    let tk: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(20),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let token = tk.lease.unwrap();

    // Explicit `restore` hitting TEST_RESIZE_FAILS keeps ownership on B.
    let err = b
        .request::<ReleaseReply>(Op::Release(Release {
            handle: sb.handle,
            restore: Some(Size { cols: 4093, rows: 4091 }),
        }))
        .unwrap_err();
    assert_eq!(err.code(), Some(code::TOO_LARGE));
    assert_eq!(term_size(&mut a, "t"), (48, 20));
    assert_eq!(
        a.request::<Empty>(Op::Resize(Resize { handle: sa.handle, cols: 90, rows: 24 })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    // Arm the resize-fail hook: `release` trying to restore `pre_lease_size` (80x24) fails
    // `too_large` and B keeps ownership.
    std::fs::write(&fail_file, "1").unwrap();
    let err = b.request::<ReleaseReply>(Op::Release(Release { handle: sb.handle, restore: None })).unwrap_err();
    assert_eq!(err.code(), Some(code::TOO_LARGE));
    assert_eq!(term_size(&mut a, "t"), (48, 20));
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st.terminals[0].subscribers.iter().find(|s| s.client == "phone-b").unwrap().role, Role::Own);

    // Drain A's backlog before dropping B so we wait cleanly on A's reinstatement event.
    let mut a_seen = Seen::default();
    for f in a.take_backlog() {
        a_seen.take(&f);
    }
    a_seen.events.clear();

    // Drop B (`Detach`) while restore still fails: drops lease, reinstates A at current size
    // (48x20), records `restore_failed` in `status.errors`, and leaves no recallable `last_lease`.
    drop(b);
    read_until(&mut a, &mut a_seen, 5, |s| s.events.contains(&Event::Role { role: Role::Own, reason: None }));
    assert_eq!(term_size(&mut a, "t"), (48, 20));

    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    assert!(
        st.errors.iter().any(|e| e.code == "restore_failed" && e.id.as_deref() == Some("t")),
        "expected restore_failed in status.errors: {:?}",
        st.errors
    );
    assert_eq!(st.terminals[0].subscribers.iter().find(|s| s.client == "wall-a").unwrap().role, Role::Own);

    // Disarm hook and confirm `last_lease` was dropped on restore_failed.
    std::fs::remove_file(&fail_file).unwrap();
    let mut c = d.client();
    let mut req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 20)));
    req.if_vacant = Some(true);
    req.transient = Some(true);
    req.lease = Some(token);
    assert_eq!(c.request::<SubscribeReply>(Op::Subscribe(req)).unwrap_err().code(), Some(code::OWNED));
}

/// (1.9) `viewport` op (and `subscribe.viewport`) records advisory per-subscriber dimensions in
/// `status` without ever resizing the PTY. Works on `watch`, `attach`, and `own`.
#[test]
fn protocol_1_9_viewport_advisory_in_status_never_resizes() {
    let d = Daemon::start();
    let mut a = Client::connect(&d.socket, "owner-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    create(&mut a, "t", &["sleep", "100"], 120, 40);

    // `subscribe.viewport` on attach + `Op::Viewport` on watch and own.
    let sa = subscribe(&mut a, "t", Role::Own, None);
    let mut b = Client::connect(&d.socket, "attach-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut sb_req = sub_1_9("t", Mode::None, Role::Attach, None, None);
    sb_req.viewport = Some(Size { cols: 48, rows: 28 });
    let sb: SubscribeReply = b.request(Op::Subscribe(sb_req)).unwrap();

    let mut w = Client::connect(&d.socket, "watch-w").unwrap();
    w.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let sw = subscribe(&mut w, "t", Role::Watch, None);

    // Before `viewport` is set on `owner-a` and `watch-w`, raw status omits `viewport`.
    let raw = a.request_raw(Op::Status).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let subs = v["status"]["terminals"][0]["subscribers"].as_array().unwrap();
    assert!(subs.iter().find(|s| s["client"] == "owner-a").unwrap().get("viewport").is_none());
    assert_eq!(
        subs.iter().find(|s| s["client"] == "attach-b").unwrap()["viewport"],
        serde_json::json!({"cols": 48, "rows": 28})
    );

    // Set viewport via `Op::Viewport` on watch, own, and update on attach.
    let _: Empty = w.request(Op::Viewport(Viewport { handle: sw.handle, cols: 80, rows: 24 })).unwrap();
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 140, rows: 45 })).unwrap();
    let _: Empty = b.request(Op::Viewport(Viewport { handle: sb.handle, cols: 64, rows: 32 })).unwrap();

    // Invalid viewport sizes and unsubscribed handle are refused.
    assert_eq!(
        b.request::<Empty>(Op::Viewport(Viewport { handle: sb.handle, cols: 0, rows: 24 })).unwrap_err().code(),
        Some(code::BAD_REQUEST)
    );
    assert_eq!(
        b.request::<Empty>(Op::Viewport(Viewport { handle: 999, cols: 80, rows: 24 })).unwrap_err().code(),
        Some(code::NO_TERMINAL)
    );

    // Status reflects all three viewports and PTY size never moved.
    assert_eq!(term_size(&mut a, "t"), (120, 40));
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let vp_of = |name: &str| st.terminals[0].subscribers.iter().find(|s| s.client == name).unwrap().viewport;
    assert_eq!(vp_of("owner-a"), Some(Size { cols: 140, rows: 45 }));
    assert_eq!(vp_of("attach-b"), Some(Size { cols: 64, rows: 32 }));
    assert_eq!(vp_of("watch-w"), Some(Size { cols: 80, rows: 24 }));
}

/// (1.9) `sync` works on `mode: "none"`, orders strictly behind prior `INPUT` `EVENT error`s,
/// behind this connection's own stalled streaming `paste` chunk, and behind held input during
/// another writer's open streaming `paste` (answering only once the paste ends and the held input
/// flushes, with `seq` covering the paste bytes).
#[test]
fn protocol_1_9_sync_ordering_mode_none_errors_and_open_paste() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--input-buffer",
        "4096",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let mut sf = follow_status(&d);

    // Part A: `mode: "none"` + `INPUT` error ordering + missing subscription errors.
    let mut watch_none = d.client();
    create(&mut watch_none, "echo", &["sh", "-c", "stty raw -echo; printf 'READY\\n'; exec cat"], 80, 24);
    assert_eq!(
        watch_none.request::<SyncReply>(Op::Sync(HandleOnly { handle: 9999 })).unwrap_err().code(),
        Some(code::NO_TERMINAL)
    );
    let sw_raw_conn = &mut d.client();
    let sw_raw = subscribe(sw_raw_conn, "echo", Role::Watch, None);
    let mut raw_seen = Seen::default();
    read_until(sw_raw_conn, &mut raw_seen, 10, |s| contains(&s.bytes, b"READY"));

    // Unsubscribed client gets `not_subscribed` for live handle.
    assert_eq!(
        watch_none.request::<SyncReply>(Op::Sync(HandleOnly { handle: sw_raw.handle })).unwrap_err().code(),
        Some(code::NOT_SUBSCRIBED)
    );

    // Watch (`mode: "none"`): `INPUT` -> `EVENT error (read_only)` strictly before `SyncReply`.
    let wn: SubscribeReply = watch_none.request(sub_req("echo", Mode::None, Role::Watch, None, None)).unwrap();
    watch_none.input(wn.handle, b"nope").unwrap();
    let sy: SyncReply = watch_none.request(Op::Sync(HandleOnly { handle: wn.handle })).unwrap();
    assert!(sy.seq > 0);
    let backlog = watch_none.take_backlog();
    assert!(
        backlog.iter().any(|f| {
            f.ty == ty::EVENT
                && f.stream == wn.handle
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { ref code, .. }) if code == code::READ_ONLY)
        }),
        "read_only EVENT error must arrive before SyncReply: {backlog:?}"
    );

    // Attach (`mode: "none"`): oversized `INPUT` (> 4096 B) -> `EVENT error (input_full)` before `SyncReply`.
    let mut c = d.client();
    let sc: SubscribeReply = c.request(sub_req("echo", Mode::None, Role::Attach, None, None)).unwrap();
    c.input(sc.handle, &vec![b'x'; 5000]).unwrap();
    let _: SyncReply = c.request(Op::Sync(HandleOnly { handle: sc.handle })).unwrap();
    let backlog = c.take_backlog();
    assert!(
        backlog.iter().any(|f| {
            f.ty == ty::EVENT
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { ref code, .. }) if code == code::INPUT_FULL)
        }),
        "input_full EVENT error must arrive before SyncReply: {backlog:?}"
    );

    // Part B: `sync` during another writer's open streaming paste waits until that paste ends and
    // the held input flushes to the PTY, with `seq` covering the paste bytes.
    let mut w = d.client();
    let sw: SubscribeReply = w.request(sub_req("echo", Mode::None, Role::Attach, None, None)).unwrap();
    let out_start = raw_seen.output.len();
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "FIRST".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    read_until(sw_raw_conn, &mut raw_seen, 10, |s| contains(&s.output[out_start..], b"FIRST"));
    let seq_after_first = raw_seen.next_seq.unwrap();

    // C sends `INPUT "HELD"` (held behind W's open paste) then `Sync` (pipelined without blocking test thread).
    c.input(sc.handle, b"HELD").unwrap();
    let sync_req = c.send_request(Op::Sync(HandleOnly { handle: sc.handle })).unwrap();
    // Wait on status event until C's 4 bytes are confirmed held in `p.held` before W sends SECOND.
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "echo" && t.input_queued == 4));

    // W sends a second paste chunk and we wait until the program echoes it (`seq_after_second`).
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "SECOND".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    read_until(sw_raw_conn, &mut raw_seen, 10, |s| contains(&s.output[out_start..], b"FIRSTSECOND"));
    let seq_after_second = raw_seen.next_seq.unwrap();
    assert!(seq_after_second > seq_after_first);
    assert!(!contains(&raw_seen.output[out_start..], b"HELD"), "HELD must stay behind open paste");

    // While W's paste is still open, C must NOT have received SyncReply yet (`Ping` round-trips
    // while `sync` stays held, and drains any `EVENT writer` frames into backlog).
    let _: Empty = c.request(Op::Ping).unwrap();
    let early_backlog = c.take_backlog();
    assert!(
        !early_backlog.iter().any(|f| {
            f.ty == ty::REPLY && serde_json::from_slice::<ReplyHead>(&f.payload).is_ok_and(|h| h.req == sync_req)
        }),
        "sync answered while held input was still behind another writer's open paste: {early_backlog:?}"
    );

    // W finishes the paste: held "HELD" flushes, then C's SyncReply arrives with seq >= seq_after_second.
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: String::new(), allow_unsafe: None, more: Some(false) }))
        .unwrap();
    let f = loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::REPLY {
            break f;
        }
        assert_eq!(f.ty, ty::EVENT, "unexpected non-event frame while waiting for SyncReply: {f:?}");
    };
    let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
    assert!(head.ok && head.req == sync_req, "{head:?}");
    let sy: SyncReply = serde_json::from_slice(&f.payload).unwrap();
    assert!(
        sy.seq >= seq_after_second,
        "sync seq {} must cover paste bytes echoed up to {} (started at {})",
        sy.seq,
        seq_after_second,
        seq_after_first
    );
    read_until(sw_raw_conn, &mut raw_seen, 10, |s| contains(&s.output[out_start..], b"FIRSTSECONDHELD"));
    assert_eq!(&raw_seen.output[out_start..], b"FIRSTSECONDHELD");

    // Rejected INPUT during another writer's open paste still delivers `EVENT error` before `SyncReply`.
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "OPEN".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    c.input(sc.handle, &vec![b'y'; 5000]).unwrap();
    let _: SyncReply = c.request(Op::Sync(HandleOnly { handle: sc.handle })).unwrap();
    let backlog = c.take_backlog();
    assert!(
        backlog.iter().any(|f| {
            f.ty == ty::EVENT
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { ref code, .. }) if code == code::INPUT_FULL)
        }),
        "rejected INPUT during open paste must deliver EVENT error before SyncReply: {backlog:?}"
    );
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: String::new(), allow_unsafe: None, more: Some(false) }))
        .unwrap();

    // Part C: `sync` behind this connection's OWN stalled streaming `paste` chunk (waiting on
    // `--input-buffer 4096`) answers strictly after that chunk's `WrittenReply`.
    let fifo = d.dir.join("go.fifo");
    let out = d.dir.join("paste.out");
    let st = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(st.success(), "mkfifo failed");
    const HALF: usize = 128 * 1024;
    let total = HALF * 2;
    let script = format!(
        "stty raw -echo; printf 'READY\\n'; read _ < '{}'; exec head -c {total} > '{}'",
        fifo.display(),
        out.display()
    );
    let mut p = d.client();
    create(&mut p, "stalled", &["sh", "-c", &script], 80, 24);
    let sp = subscribe(&mut p, "stalled", Role::Attach, None);
    let mut p_seen = Seen::default();
    read_until(&mut p, &mut p_seen, 10, |s| contains(&s.bytes, b"READY"));

    // Use 128 KiB chunks (far above kernel PTY input buffer and 4096 B `--input-buffer`): chunk 1
    // enters `self.input` (since it was empty) and leaves > 4096 B queued, so chunk 2 stalls in
    // `p.waiting` until the program unblocks on the FIFO and starts reading.
    let chunk_a = "A".repeat(HALF);
    let chunk_b = "B".repeat(HALF);
    let _: WrittenReply = p
        .request(Op::Paste(Paste { handle: sp.handle, text: chunk_a.clone(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    let paste_req = p
        .send_request(Op::Paste(Paste {
            handle: sp.handle,
            text: chunk_b.clone(),
            allow_unsafe: None,
            more: Some(false),
        }))
        .unwrap();
    let sync_req2 = p.send_request(Op::Sync(HandleOnly { handle: sp.handle })).unwrap();

    // Confirm chunk 2 is genuinely waiting for room (`paste.idle_since` is `None`) before unblocking.
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| t.id == "stalled" && t.paste.as_ref().is_some_and(|p| p.idle_since.is_none()))
    });

    // Unblock the program via the FIFO (event-driven, no sleeps) and verify reply order:
    // paste chunk reply strictly before sync reply, and all 256 KiB reach the program intact.
    std::fs::write(&fifo, b"\n").unwrap();
    let mut replies = Vec::new();
    while replies.len() < 2 {
        let f = p.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(h.ok, "{h:?}");
            replies.push(h.req);
        } else {
            p_seen.take(&f);
        }
    }
    assert_eq!(replies, [paste_req, sync_req2], "sync must answer strictly after own stalled paste chunk");
    read_until(&mut p, &mut p_seen, 10, |s| s.closed);
    let got = std::fs::read(&out).unwrap();
    assert_eq!(got.len(), total);
    assert!(got[..HALF] == *chunk_a.as_bytes() && got[HALF..] == *chunk_b.as_bytes());
}

/// (1.9) A protocol 1.8 client (sending `HELLO [1, 8]` and omitting all 1.9 fields) works
/// unchanged, and a 1.8 durable `take` without `cols`/`rows` during an active transient lease
/// clears the lease so the current size stays durable.
#[test]
fn protocol_1_8_client_compatibility() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let d = Daemon::start_with(&["--idle-exit", "0", "--status-min-interval-ms", "20", "--status-interval-ms", "20"]);
    let mut sf = follow_status(&d);
    let mut modern = d.client();
    create(&mut modern, "t", &["sleep", "100"], 120, 40);
    let mut tr_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    tr_req.transient = Some(true);
    let _tr: SubscribeReply = modern.request(Op::Subscribe(tr_req)).unwrap();

    // Raw 1.8 client connects with `proto: [1, 8]` and sends 1.8 JSON payloads (no 1.9 fields).
    let mut sock = UnixStream::connect(&d.socket).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut dec = FrameDecoder::default();
    let mut buf = [0u8; 4096];
    let mut next_frame = |s: &mut UnixStream| -> frame::Frame {
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "unexpected EOF");
            dec.feed(&buf[..n]);
        }
    };

    sock.write_all(&frame::encode(ty::HELLO, 0, br#"{"proto":[1,8],"client":"legacy-1.8"}"#)).unwrap();
    let wf = next_frame(&mut sock);
    assert_eq!(wf.ty, ty::WELCOME);
    let w: Welcome = serde_json::from_slice(&wf.payload).unwrap();
    assert_eq!(w.proto, PROTO);

    // 1.8 `subscribe` as attach: reply has no 1.9-only fields (`transient`, `generation`, `lease`).
    sock.write_all(&frame::encode(
        ty::REQUEST,
        0,
        br#"{"req":1,"op":"subscribe","id":"t","mode":"none","role":"attach"}"#,
    ))
    .unwrap();
    let rf = loop {
        let f = next_frame(&mut sock);
        if f.ty == ty::REPLY {
            break f;
        }
    };
    let v: serde_json::Value = serde_json::from_slice(&rf.payload).unwrap();
    assert_eq!(v["ok"], true);
    assert!(v.get("transient").is_none() && v.get("generation").is_none() && v.get("lease").is_none(), "{v}");
    let handle = v["handle"].as_u64().unwrap();

    // 1.8 `take` with no cols/rows during active transient lease -> durable, clears lease.
    let take_json = format!(r#"{{"req":2,"op":"take","handle":{handle}}}"#);
    sock.write_all(&frame::encode(ty::REQUEST, 0, take_json.as_bytes())).unwrap();
    let mut saw_1_9_evs = Vec::new();
    let tf = loop {
        let f = next_frame(&mut sock);
        if f.ty == ty::REPLY {
            break f;
        }
        if f.ty == ty::EVENT {
            let ev: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            if let Some(name) = ev["ev"].as_str() {
                saw_1_9_evs.push(name.to_owned());
            }
        }
    };
    let tv: serde_json::Value = serde_json::from_slice(&tf.payload).unwrap();
    assert_eq!(tv["ok"], true);
    assert_eq!(tv["role"], "own");
    assert_eq!(tv["transient"], false);
    assert!(saw_1_9_evs.iter().any(|e| e == "modes"), "1.8 client still receives modes: {saw_1_9_evs:?}");
    // 1.8 `list` keeps all 1.8 fields while adding optional `owner`.
    sock.write_all(&frame::encode(ty::REQUEST, 0, br#"{"req":3,"op":"list"}"#)).unwrap();
    let lf = loop {
        let f = next_frame(&mut sock);
        if f.ty == ty::REPLY {
            break f;
        }
    };
    let lv: serde_json::Value = serde_json::from_slice(&lf.payload).unwrap();
    assert_eq!(lv["ok"], true);
    assert_eq!(lv["terminals"][0]["owner"]["client"], "legacy-1.8");
    assert_eq!(lv["terminals"][0]["owner"]["transient"], false);

    // Dropping the 1.8 durable owner does NOT restore 120x40 (size stays 48x28).
    drop(sock);
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| t.id == "t" && t.subscribers.iter().all(|s| s.role != Role::Own))
    });
    assert_eq!(term_size(&mut modern, "t"), (48, 28));
}

/// (1.9) A `sync` held behind another writer's open streaming paste must never block its
/// connection: a transient lessee dying with a held `sync` still restores size and reinstates
/// `prior_owner` at once (before the paste ends), other requests on a connection with a held
/// `sync` are answered while `sync` waits, and `unsubscribe` fails the held `sync` with
/// `not_subscribed`.
#[test]
fn sync_held_does_not_block_eof_restore_or_other_requests() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
        "--paste-timeout-ms",
        "60000",
    ]);
    let mut sf = follow_status(&d);

    // Wall A owns durably at 120x35 (raw mode so we observe Role, Size and echoed output).
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    create(&mut a, "t", &["sh", "-c", "stty raw -echo; printf 'READY\\n'; exec cat"], 120, 35);
    let _sa: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, Some((120, 35)))).unwrap();
    let mut a_seen = Seen::default();
    read_until(&mut a, &mut a_seen, 5, |s| contains(&s.bytes, b"READY"));

    // B takes a transient lease at 48x28.
    let mut b = Client::connect(&d.socket, "lessee-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut b_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b_req.transient = Some(true);
    let sb: SubscribeReply = b.request(Op::Subscribe(b_req)).unwrap();
    assert_eq!((sb.cols, sb.rows, sb.transient), (48, 28, Some(true)));
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Role { role: Role::Attach, reason: None }))
            && s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });

    // W opens a streaming paste (`more: true`) and leaves it open.
    let mut w = Client::connect(&d.socket, "paster-w").unwrap();
    w.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let sw: SubscribeReply = w.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let out_start = a_seen.output.len();
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "FIRST".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| contains(&s.output[out_start..], b"FIRST"));
    let seq_after_first = a_seen.next_seq.unwrap();

    // Part A: B sends INPUT (held behind W's open paste), then `sync`, then dies (EOF).
    let ev_before_eof = a_seen.events.len();
    b.input(sb.handle, b"B_HELD").unwrap();
    let _b_sync = b.send_request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.input_queued == 6));
    drop(b);

    // Wall A must immediately regain ownership and 120x35 while W's paste is still open.
    read_until(&mut a, &mut a_seen, 5, |s| {
        let recent = &s.events[ev_before_eof..];
        recent.iter().any(|e| matches!(e, Event::Role { role: Role::Own, reason: None }))
            && recent.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!((term.cols, term.rows), (120, 35));
    assert!(term.paste.is_some(), "W's paste must still be open when B's EOF restores");
    assert_eq!(term.subscribers.iter().filter(|s| s.role == Role::Own).count(), 1);

    // Part B: connection C with a held `sync` keeps receiving answers to other requests while `sync` waits.
    let mut c = Client::connect(&d.socket, "client-c").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let sc: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    c.input(sc.handle, b"C_HELD").unwrap();
    let c_sync_req = c.send_request(Op::Sync(HandleOnly { handle: sc.handle })).unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.input_queued == 12));

    let _: Empty = c.request(Op::Ping).unwrap();
    let list: ListReply = c.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "t"));
    let _: Empty = c.request(Op::Viewport(Viewport { handle: sc.handle, cols: 90, rows: 30 })).unwrap();
    let c_backlog = c.take_backlog();
    assert!(
        !c_backlog.iter().any(|f| {
            f.ty == ty::REPLY && serde_json::from_slice::<ReplyHead>(&f.payload).is_ok_and(|h| h.req == c_sync_req)
        }),
        "held sync must not have answered while W's paste is still open: {c_backlog:?}"
    );
    c.stream().set_nonblocking(true).unwrap();
    let mut peek = [0u8; 1];
    let early = std::io::Read::read(&mut c.stream(), &mut peek);
    assert!(
        matches!(early, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "held sync answered early while W's paste is open: {early:?}"
    );
    c.stream().set_nonblocking(false).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    // Connection D with a held `sync` that calls `unsubscribe`: `sync` fails `not_subscribed`
    // and `unsubscribe` succeeds immediately while W's paste stays open.
    let mut d_cli = Client::connect(&d.socket, "client-d").unwrap();
    d_cli.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let sd: SubscribeReply = d_cli.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    d_cli.input(sd.handle, b"D_HELD").unwrap();
    let d_sync_req = d_cli.send_request(Op::Sync(HandleOnly { handle: sd.handle })).unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.input_queued == 18));
    let _: Empty = d_cli.request(Op::Unsubscribe(HandleOnly { handle: sd.handle })).unwrap();
    let d_backlog = d_cli.take_backlog();
    assert!(
        d_backlog.iter().any(|f| {
            f.ty == ty::REPLY
                && serde_json::from_slice::<ReplyErr>(&f.payload)
                    .is_ok_and(|e| e.req == d_sync_req && !e.ok && e.error.code == code::NOT_SUBSCRIBED)
        }),
        "unsubscribing must fail held sync with not_subscribed: {d_backlog:?}"
    );

    // W finishes the paste: C's held `sync` answers and all held input arrives after the paste in order.
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "END".into(), allow_unsafe: None, more: Some(false) }))
        .unwrap();
    let f = loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::REPLY {
            break f;
        }
        assert_eq!(f.ty, ty::EVENT, "unexpected non-event frame while waiting for SyncReply: {f:?}");
    };
    let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
    assert!(head.ok && head.req == c_sync_req, "{head:?}");
    let sy: SyncReply = serde_json::from_slice(&f.payload).unwrap();
    assert!(sy.seq >= seq_after_first, "sync seq {} < {}", sy.seq, seq_after_first);

    read_until(&mut a, &mut a_seen, 5, |s| contains(&s.output[out_start..], b"FIRSTENDB_HELDC_HELDD_HELD"));
    assert_eq!(&a_seen.output[out_start..], b"FIRSTENDB_HELDC_HELDD_HELD");
}

/// (1.9) Unsubscribing `prior_owner` clears it from `lease` and `last_lease`: re-subscribing on
/// the same connection as `attach` is never reinstated to `own` by `release`, EOF, or recall.
#[test]
fn prior_owner_cleared_on_unsubscribe_across_release_eof_and_recall() {
    let d = Daemon::start();
    let mut a = Client::connect(&d.socket, "owner-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut a, "t", &["sleep", "100"], 120, 35);

    // Wait directly on A's subscriber stream for the `EVENT owner` (strictly past `after_seq`)
    // and its paired `EVENT size` emitted by `restore_lease_on_leave`, rather than polling or
    // reading `status_follow` (which can deliver stale pre-EOF snapshots under load).
    let wait_owner_and_size = |c: &mut Client, after_seq: u64| -> (Option<OwnerInfo>, u64, (u16, u16)) {
        let mut backlog = std::collections::VecDeque::from(c.take_backlog());
        let mut next = || backlog.pop_front().unwrap_or_else(|| c.next_frame().unwrap());
        let (owner, seq) = loop {
            let f = next();
            if f.ty == ty::EVENT
                && let Ok(Event::Owner { owner, owner_seq: Some(seq), .. }) =
                    serde_json::from_slice::<Event>(&f.payload)
                && seq > after_seq
            {
                break (owner, seq);
            }
        };
        let size = loop {
            let f = next();
            if f.ty == ty::EVENT
                && let Ok(Event::Size { cols, rows, .. }) = serde_json::from_slice::<Event>(&f.payload)
            {
                break (cols, rows);
            }
        };
        (owner, seq, size)
    };

    // Learn A's conn id once.
    let sa: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Own, None, Some((120, 35)))).unwrap();
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let a_conn = st.terminals.iter().find(|t| t.id == "t").unwrap().subscribers[0].conn;

    // 1. Release path: A owns -> B takes transiently -> A unsubscribes and re-subscribes as attach -> B releases.
    let mut b = Client::connect(&d.socket, "lessee-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut b_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b_req.transient = Some(true);
    let sb: SubscribeReply = b.request(Op::Subscribe(b_req)).unwrap();
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    let sa2: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let rel: ReleaseReply = b.request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    assert_eq!((rel.role, rel.cols, rel.rows), (Role::Attach, 120, 35));
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa2.handle })).unwrap();
    let a_backlog = a.take_backlog();
    assert!(
        !a_backlog.iter().any(|f| {
            f.ty == ty::EVENT
                && matches!(
                    serde_json::from_slice::<Event>(&f.payload),
                    Ok(Event::Role { role: Role::Own, reason: None })
                )
        }),
        "A must not receive Role::Own after re-subscribing as attach: {a_backlog:?}"
    );
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert!(term.subscribers.iter().all(|s| s.role != Role::Own), "terminal must be vacant: {:?}", term.subscribers);
    assert_eq!(term.subscribers.iter().find(|s| s.conn == a_conn).unwrap().role, Role::Attach);
    let _: Empty = b.request(Op::Unsubscribe(HandleOnly { handle: sb.handle })).unwrap();
    drop(b);

    // 2. EOF path + recall: A owns -> B2 takes transiently -> A unsubscribes & re-subscribes as attach ->
    // B2 disconnects (EOF) -> vacant at 120x35 -> B3 recalls token & releases -> still vacant.
    let _: TakeReply = a
        .request(Op::Take(Take {
            handle: sa2.handle,
            cols: Some(120),
            rows: Some(35),
            if_vacant: None,
            transient: None,
            lease: None,
            recall: None,
        }))
        .unwrap();
    let mut b2 = Client::connect(&d.socket, "lessee-b2").unwrap();
    let mut b2_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b2_req.transient = Some(true);
    let sb2: SubscribeReply = b2.request(Op::Subscribe(b2_req)).unwrap();
    let tok1 = sb2.lease.clone().unwrap();
    let b2_owner_seq = sb2.owner_seq.unwrap();
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa2.handle })).unwrap();
    let sa3: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    drop(b2);
    let (owner, owner_seq, size) = wait_owner_and_size(&mut a, b2_owner_seq);
    assert_eq!((owner_seq, size), (b2_owner_seq + 1, (120, 35)));
    assert!(owner.is_none(), "EOF must leave terminal vacant: {owner:?}");
    // Owner-thread barrier: `TermOp::Detach` has stored `last_lease` and published `subs`.
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa3.handle })).unwrap();
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!((term.cols, term.rows), (120, 35));
    assert!(
        term.subscribers.iter().all(|s| s.role != Role::Own),
        "EOF must leave terminal vacant: {:?}",
        term.subscribers
    );
    assert_eq!(term.subscribers.iter().find(|s| s.conn == a_conn).unwrap().role, Role::Attach);

    let mut b3 = Client::connect(&d.socket, "lessee-b3").unwrap();
    let mut b3_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b3_req.transient = Some(true);
    b3_req.if_vacant = Some(true);
    b3_req.lease = Some(tok1.clone());
    let sb3: SubscribeReply = b3.request(Op::Subscribe(b3_req)).unwrap();
    assert_eq!(sb3.lease.as_deref(), Some(tok1.as_str()));
    let rel3: ReleaseReply = b3.request(Op::Release(Release { handle: sb3.handle, restore: None })).unwrap();
    assert_eq!((rel3.cols, rel3.rows), (120, 35));
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert!(
        term.subscribers.iter().all(|s| s.role != Role::Own),
        "recall release must leave vacant: {:?}",
        term.subscribers
    );
    let _: Empty = b3.request(Op::Unsubscribe(HandleOnly { handle: sb3.handle })).unwrap();
    drop(b3);

    // 3. Post-EOF `last_lease` path: A owns -> B4 takes transiently -> B4 disconnects (A reinstated,
    // `last_lease.prior_owner == Some(A)`) -> A unsubscribes & re-subscribes as attach ->
    // B5 recalls token & releases -> terminal must stay vacant (A stays attach).
    let _: TakeReply = a
        .request(Op::Take(Take {
            handle: sa3.handle,
            cols: Some(120),
            rows: Some(35),
            if_vacant: None,
            transient: None,
            lease: None,
            recall: None,
        }))
        .unwrap();
    let mut b4 = Client::connect(&d.socket, "lessee-b4").unwrap();
    let mut b4_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b4_req.transient = Some(true);
    let sb4: SubscribeReply = b4.request(Op::Subscribe(b4_req)).unwrap();
    let tok2 = sb4.lease.clone().unwrap();
    let b4_owner_seq = sb4.owner_seq.unwrap();
    drop(b4);
    let (owner, owner_seq, size) = wait_owner_and_size(&mut a, b4_owner_seq);
    assert_eq!((owner_seq, size), (b4_owner_seq + 1, (120, 35)));
    assert_eq!(owner.as_ref().map(|o| o.conn), Some(a_conn), "EOF must reinstate A: {owner:?}");
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa3.handle })).unwrap();
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!((term.cols, term.rows), (120, 35));
    assert_eq!(term.subscribers.iter().find(|s| s.conn == a_conn).unwrap().role, Role::Own);
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa3.handle })).unwrap();
    let _sa4: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();

    let mut b5 = Client::connect(&d.socket, "lessee-b5").unwrap();
    let mut b5_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b5_req.transient = Some(true);
    b5_req.if_vacant = Some(true);
    b5_req.lease = Some(tok2.clone());
    let sb5: SubscribeReply = b5.request(Op::Subscribe(b5_req)).unwrap();
    assert_eq!(sb5.lease.as_deref(), Some(tok2.as_str()));
    let rel5: ReleaseReply = b5.request(Op::Release(Release { handle: sb5.handle, restore: None })).unwrap();
    assert_eq!((rel5.cols, rel5.rows), (120, 35));
    let st = a.request::<StatusReply>(Op::Status).unwrap().status;
    let term = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert!(
        term.subscribers.iter().all(|s| s.role != Role::Own),
        "post-EOF unsubscribe must clear last_lease.prior_owner: {:?}",
        term.subscribers
    );
    assert_eq!(term.subscribers.iter().find(|s| s.conn == a_conn).unwrap().role, Role::Attach);
}

/// (1.9) The paster's own `sync` sent after its own `INPUT` during an open streaming paste queues
/// in `p.held` behind that held input without deadlocking the paster's connection, and answers only
/// after the paste ends and the held input is queued to the terminal in order.
#[test]
fn paster_own_sync_waits_for_held_input_without_deadlocking() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--status-min-interval-ms", "20", "--status-interval-ms", "20"]);
    let mut sf = follow_status(&d);

    let mut watch = d.client();
    create(&mut watch, "echo", &["sh", "-c", "stty raw -echo; printf 'READY\\n'; exec cat"], 80, 24);
    let _sw_raw = subscribe(&mut watch, "echo", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut watch, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut w = d.client();
    w.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let sw: SubscribeReply = w.request(sub_req("echo", Mode::None, Role::Attach, None, None)).unwrap();

    let out_start = seen.output.len();
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "FIRST".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    read_until(&mut watch, &mut seen, 10, |s| contains(&s.output[out_start..], b"FIRST"));
    let seq_after_first = seen.next_seq.unwrap();

    // Paster sends its own INPUT (held behind its own open paste), then `sync`.
    w.input(sw.handle, b"OWN_HELD").unwrap();
    let sync_req = w.send_request(Op::Sync(HandleOnly { handle: sw.handle })).unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "echo" && t.input_queued == 8));

    // Paster can still send another paste chunk and Ping while its own `sync` waits.
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "SECOND".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    read_until(&mut watch, &mut seen, 10, |s| contains(&s.output[out_start..], b"FIRSTSECOND"));
    let seq_after_second = seen.next_seq.unwrap();
    assert!(seq_after_second > seq_after_first);
    let _: Empty = w.request(Op::Ping).unwrap();

    // Confirm `sync` did NOT answer early while the paste is still open.
    let backlog = w.take_backlog();
    assert!(
        !backlog.iter().any(|f| {
            f.ty == ty::REPLY && serde_json::from_slice::<ReplyHead>(&f.payload).is_ok_and(|h| h.req == sync_req)
        }),
        "paster's own sync answered while its INPUT was still held behind its open paste: {backlog:?}"
    );
    w.stream().set_nonblocking(true).unwrap();
    let mut peek = [0u8; 1];
    let early = std::io::Read::read(&mut w.stream(), &mut peek);
    assert!(
        matches!(early, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "paster's own sync answered before paste ended: {early:?}"
    );
    w.stream().set_nonblocking(false).unwrap();
    w.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    // Close the paste: held input is queued in order, then `sync` answers with seq >= seq_after_second.
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: String::new(), allow_unsafe: None, more: Some(false) }))
        .unwrap();
    let f = w.next_frame().unwrap();
    assert_eq!(f.ty, ty::REPLY);
    let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
    assert!(head.ok && head.req == sync_req, "{head:?}");
    let sy: SyncReply = serde_json::from_slice(&f.payload).unwrap();
    assert!(
        sy.seq >= seq_after_second,
        "paster sync seq {} must cover echoed paste up to {}",
        sy.seq,
        seq_after_second
    );
    read_until(&mut watch, &mut seen, 10, |s| contains(&s.output[out_start..], b"FIRSTSECONDOWN_HELD"));
    assert_eq!(&seen.output[out_start..], b"FIRSTSECONDOWN_HELD");
}

/// (1.9) During an upgrade handoff cut (`self.cut == true`), 1.8 durable `subscribe` as `own` and
/// durable `take` keep succeeding as before, while 1.9-only `transient: true` (`subscribe`/`take`)
/// and `release` return `busy` (and `resize` continues to return `busy`).
#[test]
fn upgrade_cut_keeps_1_8_durable_own_and_take_while_rejecting_1_9_lease_ops() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "30"]);

    // Connect all test clients before the upgrade stops accepting new connections.
    let mut a = Client::connect(&d.socket, "owner-a").unwrap();
    let mut b = Client::connect(&d.socket, "lessee-b").unwrap();
    let mut c = Client::connect(&d.socket, "taker-c").unwrap();
    let mut d_cli = Client::connect(&d.socket, "sub-d").unwrap();
    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    for cli in [&mut a, &mut b, &mut c, &mut d_cli, &mut asker] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    create(&mut a, "t1", &["sleep", "100"], 100, 30);
    create(&mut a, "t2", &["sleep", "100"], 80, 24);
    let sa: SubscribeReply = a.request(sub_req("t1", Mode::None, Role::Own, None, Some((100, 30)))).unwrap();
    let mut b_req = sub_1_9("t1", Mode::None, Role::Own, None, Some((48, 28)));
    b_req.transient = Some(true);
    let sb: SubscribeReply = b.request(Op::Subscribe(b_req)).unwrap();
    let sc: SubscribeReply = c.request(sub_req("t1", Mode::None, Role::Attach, None, None)).unwrap();

    // Two FIFOs synchronize deterministically with the holder's second `--check-holder-record`
    // invocation (which runs strictly after every terminal has completed `TermOp::Cut`).
    let entered = d.dir.join("cut-entered.fifo");
    let release = d.dir.join("cut-release.fifo");
    let state = d.dir.join("trial-done");
    for p in [&entered, &release] {
        assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success());
    }
    let mut entered_fd = std::fs::OpenOptions::new().read(true).write(true).open(&entered).unwrap();
    let release_fd = std::fs::OpenOptions::new().read(true).write(true).open(&release).unwrap();
    // Keep `fd` open until Drop so `go\n` stays buffered in the FIFO if the wrapper is preempted
    // between writing `entered` and opening `release` for reading.
    struct ReleaseGuard {
        fd: std::fs::File,
        sent: bool,
    }
    impl ReleaseGuard {
        fn release(&mut self) {
            if !self.sent {
                self.sent = true;
                let _ = self.fd.write_all(b"go\n");
            }
        }
    }
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            self.release();
        }
    }
    let mut guard = ReleaseGuard { fd: release_fd, sent: false };

    let wrapper = d.dir.join("cut-gate.sh");
    let script = format!(
        "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nprintf 'cut\\n' > '{}'\nline=\nwhile [ \"$line\" != go ]; do\n  read -r line < '{}' || true\ndone\nexit 1\n",
        state.display(),
        state.display(),
        bin(),
        entered.display(),
        release.display(),
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Start holder upgrade with the wrapper: trial check runs the real binary, brain cuts every
    // terminal (`self.cut == true`), then final check signals `entered.fifo` and waits on `release.fifo`.
    let up: UpgradeReply = asker
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();
    assert_eq!(up.generation, 1);

    let mut pfds = [rustix::event::PollFd::new(&entered_fd, rustix::event::PollFlags::IN)];
    let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
    assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "upgrade never reached post-cut final check");
    let mut mark = [0u8; 4];
    entered_fd.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"cut\n");

    // `TermOp::Cut` restored t1's pre_lease_size (100x30) and reinstated A.
    assert_eq!(term_size(&mut a, "t1"), (100, 30));

    // 1.9-only operations (`release`, transient `take`, transient `subscribe`) return `busy` during the cut.
    assert_eq!(
        a.request::<ReleaseReply>(Op::Release(Release { handle: sa.handle, restore: None })).unwrap_err().code(),
        Some(code::BUSY)
    );
    // (1.13) So does `set_label`: a label set now would miss the next brain.
    assert_eq!(
        a.request::<SetLabelReply>(Op::SetLabel(SetLabel { id: "t1".into(), label: "x".into() })).unwrap_err().code(),
        Some(code::BUSY)
    );
    assert_eq!(
        c.request::<TakeReply>(Op::Take(Take {
            handle: sc.handle,
            cols: Some(60),
            rows: Some(20),
            if_vacant: None,
            transient: Some(true),
            lease: None,
            recall: None,
        }))
        .unwrap_err()
        .code(),
        Some(code::BUSY)
    );
    let mut d_tr = sub_1_9("t2", Mode::None, Role::Own, None, Some((60, 20)));
    d_tr.transient = Some(true);
    assert_eq!(d_cli.request::<SubscribeReply>(Op::Subscribe(d_tr)).unwrap_err().code(), Some(code::BUSY));

    // 1.8 durable `take` and durable `subscribe` as `own` continue to succeed during the cut.
    let tk: TakeReply = c
        .request(Op::Take(Take {
            handle: sc.handle,
            cols: Some(90),
            rows: Some(25),
            if_vacant: None,
            transient: None,
            lease: None,
            recall: None,
        }))
        .unwrap();
    assert_eq!((tk.role, tk.cols, tk.rows, tk.transient), (Role::Own, Some(90), Some(25), Some(false)));
    let sd: SubscribeReply = d_cli.request(sub_req("t2", Mode::None, Role::Own, None, Some((70, 20)))).unwrap();
    assert_eq!((sd.role, sd.cols, sd.rows, sd.transient), (Role::Own, 70, 20, Some(false)));

    // `resize` still returns `busy` during the cut (unchanged 1.8 rule).
    assert_eq!(
        c.request::<Empty>(Op::Resize(Resize { handle: sc.handle, cols: 85, rows: 25 })).unwrap_err().code(),
        Some(code::BUSY)
    );

    // Abort the final check cleanly and wait for `UpgradeFailed` (`TermOp::Resume`).
    guard.release();
    let until = Instant::now() + Duration::from_secs(15);
    let mut failed = false;
    while !failed {
        assert!(Instant::now() < until, "no upgrade_failed after releasing cut gate");
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            failed = true;
        }
    }

    // After `Resume`, 1.9 `release` and transient `take` succeed again.
    let rel: ReleaseReply = c.request(Op::Release(Release { handle: sc.handle, restore: None })).unwrap();
    assert_eq!((rel.role, rel.cols, rel.rows), (Role::Attach, 90, 25));
    let tk2: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(22),
            if_vacant: None,
            transient: Some(true),
            lease: None,
            recall: None,
        }))
        .unwrap();
    assert_eq!((tk2.role, tk2.cols, tk2.rows, tk2.transient), (Role::Own, Some(50), Some(22), Some(true)));
}

// ============================================================================
// Protocol 1.9 (t125): HELLO.client, EVENT owner, EVENT writer, mouse_grab
// ============================================================================

/// (1.9) `HELLO.client` is sanitized once on handshake (C0/C1, DEL, Unicode bidi/format and
/// line/paragraph separators stripped, clipped to <=128 UTF-8 bytes on a char boundary), and the
/// sanitized name propagates to `status`, `list`, `EVENT owner`, `EVENT writer`, and `owned`.
#[test]
fn hello_client_sanitized_bidi_controls_and_128_byte_boundary() {
    let d = Daemon::start();

    // 126 clean ASCII bytes + bidi/control noise + 4-byte char straddling byte 128 -> 126 bytes.
    let mut dirty = format!("\u{202e}\x1b[31m{}\u{2066}\x00\x7f\u{80}\u{9b}\u{200b}\u{2028}\u{feff}", "a".repeat(120));
    dirty.push('b'); // '[31m' (4) + 120 + 'b' (1) = 125; add 'c' -> 126, then '🦀' (4) -> 130 > 128!
    dirty.push('c');
    dirty.push('🦀');
    dirty.push_str("dropped");
    let want_126 = format!("[31m{}bc", "a".repeat(120));
    assert_eq!(want_126.len(), 126);

    let mut dirty_cli = Client::connect(&d.socket, &dirty).unwrap();
    dirty_cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    for feat in ["owner_meta", "writer_meta", "mouse_grab"] {
        assert!(dirty_cli.welcome.features.iter().any(|f| f == feat), "missing feature {feat}");
    }
    create(&mut dirty_cli, "t", &["sh", "-c", "stty raw -echo; printf 'READY\\n'; exec cat"], 80, 24);

    let mut obs = Client::connect(&d.socket, "observer").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _so = subscribe(&mut obs, "t", Role::Watch, None);
    let mut obs_seen = Seen::default();
    read_until(&mut obs, &mut obs_seen, 5, |s| contains(&s.bytes, b"READY"));

    let sd: SubscribeReply = dirty_cli.request(sub_req("t", Mode::None, Role::Own, None, None)).unwrap();
    dirty_cli.input(sd.handle, b"hi").unwrap();
    let _: SyncReply = dirty_cli.request(Op::Sync(HandleOnly { handle: sd.handle })).unwrap();

    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == want_126))
            && s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == want_126))
    });

    // Check `list`, `status`, and `owned` refusal all carry the exact sanitized client name.
    let list: ListReply = obs.request(Op::List).unwrap();
    let ti = list.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(ti.owner.as_ref().map(|o| o.client.as_str()), Some(want_126.as_str()));

    let st = obs.request::<StatusReply>(Op::Status).unwrap().status;
    let ts = st.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(ts.owner.as_ref().map(|o| o.client.as_str()), Some(want_126.as_str()));
    assert_eq!(ts.last_writer.as_ref().map(|w| w.client.as_str()), Some(want_126.as_str()));
    assert!(ts.subscribers.iter().any(|s| s.client == want_126));

    let mut challenger = Client::connect(&d.socket, "challenger").unwrap();
    let mut take_iv = sub_1_9("t", Mode::None, Role::Own, None, None);
    take_iv.if_vacant = Some(true);
    let err = wire_err(challenger.request::<SubscribeReply>(Op::Subscribe(take_iv)).unwrap_err());
    assert_eq!(err.code, code::OWNED);
    assert_eq!(err.owner.as_ref().map(|o| o.client.as_str()), Some(want_126.as_str()));

    // Exact 128-byte UTF-8 boundary with a 4-byte char at bytes 124..128 is kept whole.
    let mut exact = format!("{}\u{202e}🦀extra", "x".repeat(124));
    let want_128 = format!("{}🦀", "x".repeat(124));
    assert_eq!(want_128.len(), 128);
    let mut exact_cli = Client::connect(&d.socket, &exact).unwrap();
    let _se: SubscribeReply = exact_cli.request(sub_req("t", Mode::None, Role::Own, None, None)).unwrap();
    let list2: ListReply = obs.request(Op::List).unwrap();
    assert_eq!(
        list2.terminals.iter().find(|t| t.id == "t").unwrap().owner.as_ref().map(|o| o.client.as_str()),
        Some(want_128.as_str())
    );
    exact.clear();
}

/// (1.9) `EVENT owner` is emitted on subscribe, on lag resync, and on every ownership transition
/// strictly before `EVENT size` (durable take/subscribe, transient take, release, EOF restore and
/// reinstatement, recall, upgrade cut, and durable unsubscribe), and surfaced in `list`/`status`.
#[test]
fn event_owner_on_subscribe_resync_and_every_transition_before_size() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--upgrade-deadline",
        "30",
        "--lossy-queue",
        "16384",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let mut obs = Client::connect(&d.socket, "observer").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs, "t", &["sleep", "100"], 100, 30);

    // 1. Fresh subscribe on vacant terminal receives `Owner { owner: None }` and `Writer { writer: None }`.
    let _so: SubscribeReply = obs.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    let mut obs_seen = Seen::default();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, .. }))
            && s.events.contains(&Event::Writer { writer: None })
    });
    assert_eq!(obs.request::<ListReply>(Op::List).unwrap().terminals[0].owner, None);
    assert_eq!(obs.request::<StatusReply>(Op::Status).unwrap().status.terminals[0].owner, None);

    // 2. Durable `subscribe(own)` with resize -> existing subscriber hears `Owner` strictly before `Size`.
    obs_seen.events.clear();
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let sa: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Own, None, Some((120, 35)))).unwrap();
    let mut a_seen = Seen::default();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events
            .iter()
            .any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "wall-a" && !o.transient))
    });
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let ow_pos = obs_seen
        .events
        .iter()
        .position(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "wall-a" && !o.transient))
        .unwrap();
    let sz_pos = obs_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(ow_pos < sz_pos, "Owner must precede Size on subscribe(own): {:?}", obs_seen.events);

    // Durable self re-take must NOT emit a duplicate `Owner` event.
    obs_seen.events.clear();
    let _: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(120), rows: Some(35), ..Default::default() })).unwrap();
    let _: Empty = obs.request(Op::Ping).unwrap();
    assert!(
        !obs.take_backlog().iter().any(|f| {
            f.ty == ty::EVENT && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Owner { .. }))
        }),
        "same-owner durable re-take must not emit duplicate EVENT owner"
    );

    // 3. Transient `take` (B over A) -> A hears `Role(Attach) < Owner(B, transient: true) < Size(48x28)`.
    let mut b = Client::connect(&d.socket, "phone-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    a_seen.events.clear();
    let tk_b: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            if_vacant: None,
            transient: Some(true),
            lease: None,
            recall: None,
        }))
        .unwrap();
    assert_eq!(tk_b.transient, Some(true));
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Attach, reason: None }).unwrap();
    let o_pos = a_seen
        .events
        .iter()
        .position(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "phone-b" && o.transient))
        .unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on transient take: {:?}", a_seen.events);

    // Transient -> durable self-upgrade emits `Owner { transient: false }`.
    a_seen.events.clear();
    let _: TakeReply = b.request(Op::Take(Take { handle: sb.handle, ..Default::default() })).unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events
            .iter()
            .any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "phone-b" && !o.transient))
    });

    // Durable `release` emits `Owner { owner: None }` and `list`/`status` show vacant.
    a_seen.events.clear();
    let _: ReleaseReply = b.request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, .. })));
    assert_eq!(obs.request::<ListReply>(Op::List).unwrap().terminals[0].owner, None);

    // 4. Transient `release` (B2 over A) -> A hears `Role(Own) < Owner(A, false) < Size(120x35)`.
    let _: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(120), rows: Some(35), ..Default::default() })).unwrap();
    let _: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            if_vacant: None,
            transient: Some(true),
            lease: None,
            recall: None,
        }))
        .unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    a_seen.events.clear();
    let _: ReleaseReply = b.request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Own, reason: None }).unwrap();
    let o_pos = a_seen
        .events
        .iter()
        .position(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "wall-a" && !o.transient))
        .unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on transient release: {:?}", a_seen.events);

    // 5. Transient EOF restore + same-generation `lease` recall.
    let mut b2 = Client::connect(&d.socket, "phone-b2").unwrap();
    let mut b2_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b2_req.transient = Some(true);
    let sb2: SubscribeReply = b2.request(Op::Subscribe(b2_req)).unwrap();
    let tok = sb2.lease.clone().unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    a_seen.events.clear();
    drop(b2);
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Own, reason: None }).unwrap();
    let o_pos = a_seen
        .events
        .iter()
        .position(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "wall-a" && !o.transient))
        .unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on EOF restore: {:?}", a_seen.events);

    // Same-gen recall by b3 -> A hears `Role(Attach) < Owner(phone-b3, true) < Size(48x28)`.
    let mut b3 = Client::connect(&d.socket, "phone-b3").unwrap();
    b3.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut b3_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    b3_req.transient = Some(true);
    b3_req.if_vacant = Some(true);
    b3_req.lease = Some(tok);
    a_seen.events.clear();
    let _sb3: SubscribeReply = b3.request(Op::Subscribe(b3_req)).unwrap();
    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Attach, reason: None }).unwrap();
    let o_pos = a_seen
        .events
        .iter()
        .position(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "phone-b3" && o.transient))
        .unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on recall: {:?}", a_seen.events);

    // 6. Upgrade cut (`TermOp::Cut`) while b3 holds transient lease -> both A and b3 hear `Role < Owner(wall-a) < Size(120x35)`.
    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let entered = d.dir.join("own-cut-entered.fifo");
    let release = d.dir.join("own-cut-release.fifo");
    let state = d.dir.join("own-trial-done");
    for p in [&entered, &release] {
        assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success());
    }
    let mut entered_fd = std::fs::OpenOptions::new().read(true).write(true).open(&entered).unwrap();
    let release_fd = std::fs::OpenOptions::new().read(true).write(true).open(&release).unwrap();
    // Keep `fd` open until Drop so `go\n` stays buffered in the FIFO if the wrapper is preempted
    // between writing `entered` and opening `release` for reading.
    struct Guard {
        fd: std::fs::File,
        sent: bool,
    }
    impl Guard {
        fn go(&mut self) {
            if !self.sent {
                self.sent = true;
                let _ = self.fd.write_all(b"go\n");
            }
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            self.go();
        }
    }
    let mut guard = Guard { fd: release_fd, sent: false };
    let wrapper = d.dir.join("own-cut-gate.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nprintf 'cut\\n' > '{}'\nline=\nwhile [ \"$line\" != go ]; do\n  read -r line < '{}' || true\ndone\nexit 1\n",
            state.display(),
            state.display(),
            bin(),
            entered.display(),
            release.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    a_seen.events.clear();
    let mut b3_seen = Seen::default();
    read_until(&mut b3, &mut b3_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "phone-b3"))
    });
    b3_seen.events.clear();

    let _: UpgradeReply = asker
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();
    let mut pfds = [rustix::event::PollFd::new(&entered_fd, rustix::event::PollFlags::IN)];
    let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
    assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1);
    let mut mark = [0u8; 4];
    entered_fd.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"cut\n");

    read_until(&mut a, &mut a_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let r_pos = a_seen.events.iter().position(|e| *e == Event::Role { role: Role::Own, reason: None }).unwrap();
    let o_pos = a_seen
        .events
        .iter()
        .position(|e| {
            matches!(
                e,
                Event::Owner { owner: Some(o), owner_seq: Some(_), reason: Some(r) }
                    if o.client == "wall-a" && !o.transient && r == "upgrade"
            )
        })
        .unwrap();
    let s_pos = a_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on cut (A): {:?}", a_seen.events);

    read_until(&mut b3, &mut b3_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let r_pos = b3_seen
        .events
        .iter()
        .position(|e| *e == Event::Role { role: Role::Attach, reason: Some("upgrade".into()) })
        .unwrap();
    let o_pos = b3_seen
        .events
        .iter()
        .position(|e| {
            matches!(
                e,
                Event::Owner { owner: Some(o), owner_seq: Some(_), reason: Some(r) }
                    if o.client == "wall-a" && !o.transient && r == "upgrade"
            )
        })
        .unwrap();
    let s_pos = b3_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
    assert!(r_pos < o_pos && o_pos < s_pos, "Role < Owner < Size on cut (B3): {:?}", b3_seen.events);

    guard.go();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }

    // Durable `unsubscribe` (A leaves) -> observer hears `Owner { owner: None }`, and `list`
    // immediately reflects `owner: None` because `TermInfo.owner` is published before `EVENT owner`.
    let _ = obs.take_backlog();
    obs_seen.events.clear();
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    read_until(&mut obs, &mut obs_seen, 5, |s| s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, .. })));
    assert_eq!(
        obs.request::<ListReply>(Op::List).unwrap().terminals[0].owner,
        None,
        "TermInfo.owner must be None once EVENT owner arrived"
    );

    // 7. Lag resync delivers current `Owner` and `Writer` in `send_state` after `Lagged` + `REPAINT`.
    let mut flood_ctl = Client::connect(&d.socket, "flood-owner").unwrap();
    flood_ctl.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let flood_fifo = d.dir.join("flood-go.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&flood_fifo).status().unwrap().success());
    create(
        &mut flood_ctl,
        "flood",
        &[
            "sh",
            "-c",
            &format!("read -r _ < '{}'; seq 1 80000; printf 'DONE\\n'; exec sleep 100", flood_fifo.display()),
        ],
        80,
        24,
    );
    let mut lagged_cli = Client::connect(&d.socket, "slow-viewer").unwrap();
    lagged_cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _sl = subscribe(&mut lagged_cli, "flood", Role::Watch, Some(Flow::Lossy));
    let sf_own: SubscribeReply =
        flood_ctl.request(sub_req("flood", Mode::None, Role::Own, Some(Flow::Lossy), None)).unwrap();
    flood_ctl.input(sf_own.handle, b"typed").unwrap();

    // Unblock flood while `lagged_cli` stops reading; wait until status reports `lagging == true`
    // and program finished writing (`DONE` in capture), then drain `lagged_cli`.
    let mut sf = follow_status(&d);
    std::fs::write(&flood_fifo, b"\n").unwrap();
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| {
            t.id == "flood" && t.subscribers.iter().any(|s| s.client == "slow-viewer" && (s.lagging || s.lags > 0))
        })
    });
    let mut lag_seen = Seen::default();
    read_until(&mut lagged_cli, &mut lag_seen, 15, |s| {
        let Some(p) = s.events.iter().position(|e| matches!(e, Event::Lagged { .. })) else {
            return false;
        };
        let after = &s.events[p + 1..];
        after.iter().any(|e| {
            matches!(
                e,
                Event::Owner { owner: Some(o), owner_seq, reason: None }
                    if o.client == "flood-owner" && !o.transient && *owner_seq == sf_own.owner_seq
            )
        }) && after.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "flood-owner"))
    });
}

/// (1.9) `EVENT writer` and `status.last_writer`: edge-triggered on writer `conn` changes (no
/// duplicate when the same connection writes again), sent in `send_state` on subscribe, excludes
/// focus-only `\x1b[I`/`\x1b[O`, wheel (both mouse-tracking and alternate-scroll), mouse
/// `Move`/`Release`, and daemon query replies, counts mixed focus+typing `INPUT`, and clears to
/// `null` on `unsubscribe`, `Detach`, and terminal close (before `exit`/`closed`).
#[test]
fn event_writer_edges_exclusions_and_clears() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--status-min-interval-ms", "20", "--status-interval-ms", "20"]);
    let mut sf = follow_status(&d);

    let mut obs = Client::connect(&d.socket, "observer").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(
        &mut obs,
        "t",
        &["sh", "-c", "stty raw -echo; printf '\\033[?1002h\\033[?1006h\\033[?1004hREADY\\n'; exec cat"],
        80,
        24,
    );
    let _so = subscribe(&mut obs, "t", Role::Watch, None);
    let mut obs_seen = Seen::default();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        contains(&s.bytes, b"READY") && s.events.contains(&Event::Writer { writer: None })
    });
    assert_eq!(obs.request::<StatusReply>(Op::Status).unwrap().status.terminals[0].last_writer, None);

    let mut a = Client::connect(&d.socket, "writer-a").unwrap();
    let mut b = Client::connect(&d.socket, "writer-b").unwrap();
    for cli in [&mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let sa: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();

    // 1. A writes via INPUT -> edge emits `Writer(writer-a)`.
    obs_seen.events.clear();
    a.input(sa.handle, b"hello").unwrap();
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa.handle })).unwrap();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-a"))
    });
    assert_eq!(
        obs.request::<StatusReply>(Op::Status).unwrap().status.terminals[0]
            .last_writer
            .as_ref()
            .map(|w| w.client.as_str()),
        Some("writer-a")
    );

    // 2. Late subscriber receives current `Writer(writer-a)` in `send_state` on subscribe.
    let mut late = Client::connect(&d.socket, "late-viewer").unwrap();
    late.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let _sl: SubscribeReply = late.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    let mut late_seen = Seen::default();
    read_until(&mut late, &mut late_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-a"))
    });
    drop(late);

    // 3. Same connection A writes again via INPUT, key, paste, and non-wheel mouse press -> NO extra `EVENT writer`.
    obs_seen.events.clear();
    a.input(sa.handle, b"again").unwrap();
    let _: WrittenReply = a
        .request(Op::Key(Key {
            handle: sa.handle,
            code: "KeyX".into(),
            key: "x".into(),
            text: "x".into(),
            ..Default::default()
        }))
        .unwrap();
    let _: WrittenReply = a
        .request(Op::Paste(Paste { handle: sa.handle, text: "pasted".into(), allow_unsafe: None, more: None }))
        .unwrap();
    let _: WrittenReply = a
        .request(Op::Mouse(Mouse {
            handle: sa.handle,
            action: MouseAction::Press,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    let _: WrittenReply = a
        .request(Op::Mouse(Mouse {
            handle: sa.handle,
            action: MouseAction::Release,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa.handle })).unwrap();

    // 4. Exclusions from B: focus-only `\x1b[I`, `\x1b[O`, `\x1b[I\x1b[O`, wheel, mouse Move/Release,
    // and daemon query reply (`\x1b[c` echoed by cat -> triggers DA1 reply from termd!) must NOT change writer.
    b.input(sb.handle, b"\x1b[I").unwrap();
    b.input(sb.handle, b"\x1b[O").unwrap();
    b.input(sb.handle, b"\x1b[I\x1b[O").unwrap();
    let _: WrittenReply = b
        .request(Op::Mouse(Mouse {
            handle: sb.handle,
            action: MouseAction::Press,
            button: MouseButton::WheelUp,
            col: 2.0,
            row: 2.0,
            mods: vec![],
        }))
        .unwrap();
    let _: WrittenReply = b
        .request(Op::Mouse(Mouse {
            handle: sb.handle,
            action: MouseAction::Move,
            button: MouseButton::None,
            col: 3.0,
            row: 3.0,
            mods: vec![],
        }))
        .unwrap();
    let _: WrittenReply = b
        .request(Op::Mouse(Mouse {
            handle: sb.handle,
            action: MouseAction::Release,
            button: MouseButton::Left,
            col: 3.0,
            row: 3.0,
            mods: vec![],
        }))
        .unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();

    // Trigger a daemon query reply (create a separate terminal that emits DA1 `\x1b[c` -> termd answers it).
    create(
        &mut obs,
        "q",
        &["sh", "-c", "stty raw -echo; printf '\\033[c'; head -c 5 >/dev/null; printf 'REPLIED\\n'; exec sleep 100"],
        80,
        24,
    );
    let _sq = subscribe(&mut obs, "q", Role::Watch, None);
    let mut q_seen = Seen::default();
    read_until(&mut obs, &mut q_seen, 5, |s| contains(&s.bytes, b"REPLIED"));
    assert!(
        !q_seen.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(_) })),
        "daemon query reply must never set last_writer: {:?}",
        q_seen.events
    );
    assert_eq!(
        obs.request::<StatusReply>(Op::Status)
            .unwrap()
            .status
            .terminals
            .iter()
            .find(|t| t.id == "q")
            .unwrap()
            .last_writer,
        None
    );

    // Alternate-scroll wheel without mouse tracking must also NOT set last_writer.
    let mut alt_c = Client::connect(&d.socket, "alt-wheel").unwrap();
    create(&mut alt_c, "alt", &["sh", "-c", "stty raw -echo; printf '\\033[?1049hREADY\\n'; exec cat"], 80, 24);
    let salt = subscribe(&mut alt_c, "alt", Role::Attach, None);
    let mut alt_seen = Seen::default();
    read_until(&mut alt_c, &mut alt_seen, 5, |s| contains(&s.bytes, b"READY"));
    let wr: WrittenReply = alt_c
        .request(Op::Mouse(Mouse {
            handle: salt.handle,
            action: MouseAction::Press,
            button: MouseButton::WheelDown,
            col: 0.0,
            row: 0.0,
            mods: vec![],
        }))
        .unwrap();
    assert_eq!(wr.written, 3); // `\x1b[B`
    assert_eq!(
        alt_c
            .request::<StatusReply>(Op::Status)
            .unwrap()
            .status
            .terminals
            .iter()
            .find(|t| t.id == "alt")
            .unwrap()
            .last_writer,
        None
    );

    // Verify `t` is STILL owned/last-written by `writer-a` with ZERO extra `Writer` events so far.
    assert_eq!(
        obs.request::<StatusReply>(Op::Status)
            .unwrap()
            .status
            .terminals
            .iter()
            .find(|t| t.id == "t")
            .unwrap()
            .last_writer
            .as_ref()
            .map(|w| w.client.as_str()),
        Some("writer-a")
    );
    let obs_backlog = obs.take_backlog();
    let extra_writers = obs_backlog
        .iter()
        .filter(|f| {
            f.ty == ty::EVENT
                && f.stream == _so.handle
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Writer { .. }))
        })
        .count();
    assert_eq!(extra_writers, 0, "same writer / focus / wheel must emit zero EVENT writer: {obs_backlog:?}");

    // 5. Mixed case: INPUT carrying a focus report PLUS typed text counts as writing!
    b.input(sb.handle, b"\x1b[Ityped-after-focus").unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let mut t_seen = Seen::default();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-b"))
    });

    // 6. Switching via `key`, `paste`, and non-wheel `mouse` press each emit one edge.
    t_seen.events.clear();
    let _: WrittenReply = a
        .request(Op::Key(Key {
            handle: sa.handle,
            code: "KeyK".into(),
            key: "k".into(),
            text: "k".into(),
            ..Default::default()
        }))
        .unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-a"))
    });

    t_seen.events.clear();
    let _: WrittenReply = b
        .request(Op::Paste(Paste { handle: sb.handle, text: "from-b".into(), allow_unsafe: None, more: None }))
        .unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-b"))
    });

    t_seen.events.clear();
    let _: WrittenReply = a
        .request(Op::Mouse(Mouse {
            handle: sa.handle,
            action: MouseAction::Press,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-a"))
    });

    // 7. `Unsubscribe` clears `last_writer` and emits `Writer { writer: None }`.
    t_seen.events.clear();
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| s.events.contains(&Event::Writer { writer: None }));
    assert_eq!(
        obs.request::<StatusReply>(Op::Status)
            .unwrap()
            .status
            .terminals
            .iter()
            .find(|t| t.id == "t")
            .unwrap()
            .last_writer,
        None
    );

    // 8. `Detach` (EOF) clears `last_writer` and emits `Writer { writer: None }`.
    t_seen.events.clear();
    b.input(sb.handle, b"b-before-drop").unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-b"))
    });
    t_seen.events.clear();
    drop(b);
    read_until(&mut obs, &mut t_seen, 5, |s| s.events.contains(&Event::Writer { writer: None }));
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.last_writer.is_none()));

    // 9. Terminal close clears `last_writer` and emits `Writer { writer: None }` before `Exit` and `Closed`.
    let mut c = Client::connect(&d.socket, "writer-c").unwrap();
    let sc: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    t_seen.events.clear();
    c.input(sc.handle, b"bye").unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.client == "writer-c"))
    });
    t_seen.events.clear();
    let _: Empty = c.request(Op::Kill(Kill { id: "t".into(), signal: Some("KILL".into()) })).unwrap();
    read_until(&mut obs, &mut t_seen, 5, |s| s.closed);
    let w_pos = t_seen.events.iter().position(|e| *e == Event::Writer { writer: None }).expect("writer null on close");
    let e_pos = t_seen.events.iter().position(|e| matches!(e, Event::Exit { .. })).unwrap();
    let c_pos = t_seen.events.iter().position(|e| *e == Event::Closed { ver: None }).unwrap();
    assert!(w_pos < e_pos && e_pos < c_pos, "Writer(None) < Exit < Closed: {:?}", t_seen.events);
}

/// Helper process for `mouse_grab_per_conn_last_cell_takeover_eof_sigkill_and_tracking_off`.
#[test]
fn sigkill_mouse_grab_helper() {
    let Ok(sock) = std::env::var("G3D_TEST_MGRAB_SOCK") else { return };
    use std::io::{Read, Write};
    let mut c = Client::connect(std::path::Path::new(&sock), "sigkill-grabber").unwrap();
    let s: SubscribeReply = c.request(sub_req("m", Mode::None, Role::Attach, None, None)).unwrap();
    let _: WrittenReply = c
        .request(Op::Mouse(Mouse {
            handle: s.handle,
            action: MouseAction::Press,
            button: MouseButton::Left,
            col: 2.0,
            row: 3.0,
            mods: vec![],
        }))
        .unwrap();
    let _: WrittenReply = c
        .request(Op::Mouse(Mouse {
            handle: s.handle,
            action: MouseAction::Move,
            button: MouseButton::Left,
            col: 7.0,
            row: 4.0,
            mods: vec![],
        }))
        .unwrap();
    println!("\nGRABBED");
    std::io::stdout().flush().unwrap();
    let mut b = [0u8; 1];
    let _ = std::io::stdin().read(&mut b);
}

/// (1.9) Timerless `mouse_grab` and per-connection `last_cell`: independent motion dedup across
/// connections, dropping other connections' Move/Release (`written: 0`) while passing wheel
/// through, takeover by another connection's press (synthesizing old release first), synthesized
/// release on EOF / `Unsubscribe` / `SIGKILL` across formats (SGR, default, urxvt, SGR-pixels),
/// and dropping the grab cleanly without synthesis when mouse tracking turns off.
#[test]
fn mouse_grab_per_conn_last_cell_takeover_eof_sigkill_and_tracking_off() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let hexdump = |setup: &str| {
        format!(
            "stty raw -echo; printf '{setup}'; printf 'READY\\n'; \
             while :; do b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); \
             [ -z \"$b\" ] && exit 0; printf '[%s]' \"$b\"; done"
        )
    };
    let hex = |bytes: &[u8]| -> Vec<u8> { bytes.iter().map(|b| format!("[{b:02x}]")).collect::<String>().into_bytes() };
    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });

    let d = Daemon::start();

    // 1. Per-connection `last_cell` deduplication under any-event + SGR (1003 + 1006).
    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs, "m", &["sh", "-c", &hexdump("\\033[?1003h\\033[?1006h")], 80, 24);
    let _so = subscribe(&mut obs, "m", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut a = Client::connect(&d.socket, "ptr-a").unwrap();
    let mut b = Client::connect(&d.socket, "ptr-b").unwrap();
    let sa: SubscribeReply = a.request(sub_req("m", Mode::None, Role::Attach, None, None)).unwrap();
    let sb: SubscribeReply = b.request(sub_req("m", Mode::None, Role::Attach, None, None)).unwrap();

    let r1: WrittenReply = a.request(mop(sa.handle, MouseAction::Move, MouseButton::None, 5.1, 5.0)).unwrap();
    assert!(r1.written > 0);
    let r2: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::None, 10.1, 10.0)).unwrap();
    assert!(r2.written > 0);
    // A moves within cell (5, 5): A's own encoder `last_cell` was NOT clobbered by B's move!
    let r3: WrittenReply = a.request(mop(sa.handle, MouseAction::Move, MouseButton::None, 5.9, 5.0)).unwrap();
    assert_eq!(r3.written, 0, "B's move must not clobber A's per-connection last_cell");

    // 2. While A holds grab, B's Move/Release are dropped (`written: 0`), B's wheel passes through,
    // and B's non-wheel Press synthesizes A's release strictly before B's press.
    let from = seen.output.len();
    let _: WrittenReply = a.request(mop(sa.handle, MouseAction::Press, MouseButton::Left, 3.0, 5.0)).unwrap();
    let _: WrittenReply = a.request(mop(sa.handle, MouseAction::Move, MouseButton::Left, 6.0, 7.0)).unwrap();

    let bm: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::None, 1.0, 1.0)).unwrap();
    assert_eq!(bm.written, 0, "B's move must be dropped during A's grab");
    let bm2: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert_eq!(bm2.written, 0, "B's drag must be dropped during A's grab");
    let br: WrittenReply = b.request(mop(sb.handle, MouseAction::Release, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert_eq!(br.written, 0, "B's release must be dropped during A's grab");
    let bw: WrittenReply = b.request(mop(sb.handle, MouseAction::Press, MouseButton::WheelUp, 1.0, 1.0)).unwrap();
    assert!(bw.written > 0, "B's wheel must pass through during A's grab");
    let want_wheel = hex(b"\x1b[<64;2;2M");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[from..], &want_wheel));

    // Takeover: B presses Right at (1, 2) -> A's release at (6, 7) strictly precedes B's press at (1, 2)!
    let before_takeover = seen.output.len();
    let bp: WrittenReply = b.request(mop(sb.handle, MouseAction::Press, MouseButton::Right, 1.0, 2.0)).unwrap();
    assert_eq!(bp.written, b"\x1b[<2;2;3M".len() as u64);
    let want_takeover = hex(b"\x1b[<0;7;8m\x1b[<2;2;3M");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_takeover..], &want_takeover));

    // 3. EOF (`drop(b)`) after B drags to (8, 9) synthesizes release `\x1b[<2;9;10m`.
    let _: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::Right, 8.0, 9.0)).unwrap();
    let before_eof = seen.output.len();
    drop(b);
    let want_eof = hex(b"\x1b[<2;9;10m");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_eof..], &want_eof));

    // 4. `Unsubscribe` while holding two buttons (`Left`, `Middle`) releases both at `last_pos`.
    let _: WrittenReply = a.request(mop(sa.handle, MouseAction::Press, MouseButton::Left, 4.0, 5.0)).unwrap();
    let _: WrittenReply = a.request(mop(sa.handle, MouseAction::Press, MouseButton::Middle, 4.0, 5.0)).unwrap();
    let before_unsub = seen.output.len();
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    let want_unsub = hex(b"\x1b[<0;5;6m\x1b[<1;5;6m");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_unsub..], &want_unsub));

    // 5. `SIGKILL` of a process holding a grab synthesizes release at its last dragged cell (7, 4).
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let exe = std::env::current_exe().unwrap();
    let mut child = KillOnDrop(
        Command::new(exe)
            .args(["--exact", "sigkill_mouse_grab_helper", "--nocapture", "--test-threads=1"])
            .env("G3D_TEST_MGRAB_SOCK", &d.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(child.0.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "sigkill_mouse_grab_helper exited before GRABBED");
        if line.contains("GRABBED") {
            break;
        }
    }
    let before_kill = seen.output.len();
    child.0.kill().unwrap();
    let _ = child.0.wait();
    let want_kill = hex(b"\x1b[<0;8;5m");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_kill..], &want_kill));

    // 6. Mouse tracking turning OFF drops grab without synthesizing; turning it back ON and
    // disconnecting emits NO stale release.
    let off_fifo = d.dir.join("toggle-off.fifo");
    let on_fifo = d.dir.join("toggle-on.fifo");
    for p in [&off_fifo, &on_fifo] {
        assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
    }
    let toggle_script = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY\\n'; \
         read -r _ < '{off}'; printf '\\033[?1002l'; \
         read -r _ < '{on}'; printf '\\033[?1002h'; \
         exec cat",
        off = off_fifo.display(),
        on = on_fifo.display(),
    );
    let mut tog_obs = Client::connect(&d.socket, "tog-obs").unwrap();
    tog_obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut tog_obs, "tog", &["sh", "-c", &toggle_script], 80, 24);
    let _stog = subscribe(&mut tog_obs, "tog", Role::Watch, None);
    let mut tog_seen = Seen::default();
    read_until(&mut tog_obs, &mut tog_seen, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut holder = Client::connect(&d.socket, "tog-holder").unwrap();
    let sh: SubscribeReply = holder.request(sub_req("tog", Mode::None, Role::Attach, None, None)).unwrap();
    let _: WrittenReply = holder.request(mop(sh.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap();

    // Disable mouse tracking -> wait for Modes { mouse: false } AFTER press.
    let ev_before_off = tog_seen.events.len();
    std::fs::write(&off_fifo, b"off\n").unwrap();
    read_until(&mut tog_obs, &mut tog_seen, 10, |s| {
        s.events[ev_before_off..].iter().any(|e| matches!(e, Event::Modes(m) if !m.mouse))
    });
    let ev_after_off = tog_seen.events.len();
    // Re-enable mouse tracking -> wait for Modes { mouse: true }.
    std::fs::write(&on_fifo, b"on\n").unwrap();
    read_until(&mut tog_obs, &mut tog_seen, 10, |s| {
        s.events[ev_after_off..].iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    // Unsubscribe `holder` (reply-ordered on the owner thread so any stale release would strictly
    // precede `CLEAN`), then have a fresh client type sentinel `CLEAN`: no release bytes may precede it!
    let before_drop = tog_seen.output.len();
    let _: Empty = holder.request(Op::Unsubscribe(HandleOnly { handle: sh.handle })).unwrap();
    let mut checker = Client::connect(&d.socket, "tog-check").unwrap();
    let sc: SubscribeReply = checker.request(sub_req("tog", Mode::None, Role::Attach, None, None)).unwrap();
    checker.input(sc.handle, b"CLEAN").unwrap();
    read_until(&mut tog_obs, &mut tog_seen, 10, |s| contains(&s.output[before_drop..], b"CLEAN"));
    assert!(
        !contains(&tog_seen.output[before_drop..], b"\x1b[<0;3;3m"),
        "tracking-off must clear grab without stale release: {:?}",
        String::from_utf8_lossy(&tog_seen.output[before_drop..])
    );

    // 7. Synthesized release across default (1000), urxvt (1015), and SGR-pixels (1016) formats on EOF.
    for (name, setup, col, row, want_bytes) in [
        ("fmt-def", "\\033[?1000h", 3.0, 5.0, &b"\x1b[M#$&"[..]),
        ("fmt-urxvt", "\\033[?1002h\\033[?1015h", 4.0, 5.0, &b"\x1b[35;5;6M"[..]),
        ("fmt-px", "\\033[?1003h\\033[?1016h", 3.5, 5.25, &b"\x1b[<0;28;84m"[..]),
    ] {
        let mut o = Client::connect(&d.socket, "fmt-obs").unwrap();
        o.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        create(&mut o, name, &["sh", "-c", &hexdump(setup)], 80, 24);
        let _so = subscribe(&mut o, name, Role::Watch, None);
        let mut s = Seen::default();
        read_until(&mut o, &mut s, 10, |x| contains(&x.bytes, b"READY"));

        let mut p = Client::connect(&d.socket, "fmt-ptr").unwrap();
        let sp: SubscribeReply = p.request(sub_req(name, Mode::None, Role::Attach, None, None)).unwrap();
        let wr: WrittenReply = p.request(mop(sp.handle, MouseAction::Press, MouseButton::Left, col, row)).unwrap();
        assert!(wr.written > 0, "{name}");
        let start = s.output.len();
        drop(p);
        let want = hex(want_bytes);
        read_until(&mut o, &mut s, 10, |x| contains(&x.output[start..], &want));
    }
}

/// (1.9) `mouse_grab` across both a failed upgrade (`Cut` + `Resume`) and a successful upgrade:
/// - Failed upgrade: the cut's synthesized release reaches the program; after `Resume`, A's
///   subsequent held-button `move` and real `release` are dropped (`written: 0`) so no duplicate
///   release reaches the program, B's hover passes through, and A's next press starts a new grab
///   (dropping B's hover again).
/// - Successful upgrade: the cut's synthesized release reaches the program before handoff and is
///   visible on generation 2.
#[test]
fn protocol_1_9_mouse_grab_failed_and_successful_upgrade() {
    use std::os::unix::fs::PermissionsExt;

    let hexdump = "stty raw -echo; printf '\\033[?1003h\\033[?1006hREADY\\n'; \
         while :; do b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); \
         [ -z \"$b\" ] && exit 0; printf '[%s]' \"$b\"; done";
    let hex = |bytes: &[u8]| -> Vec<u8> { bytes.iter().map(|b| format!("[{b:02x}]")).collect::<String>().into_bytes() };
    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });

    let d = Daemon::start();
    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let instance = obs.welcome.instance.clone().expect("instance");
    create(&mut obs, "m", &["sh", "-c", hexdump], 80, 24);
    let _so = subscribe(&mut obs, "m", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut a = Client::connect(&d.socket, "ptr-a").unwrap();
    let mut b = Client::connect(&d.socket, "ptr-b").unwrap();
    let sa: SubscribeReply = a.request(sub_req("m", Mode::None, Role::Attach, None, None)).unwrap();
    let sb: SubscribeReply = b.request(sub_req("m", Mode::None, Role::Attach, None, None)).unwrap();

    // 1. A presses Left at (2, 2); B's hover is dropped while A holds the grab.
    let w1: WrittenReply = a.request(mop(sa.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert!(w1.written > 0);
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output, &hex(b"\x1b[<0;3;3M")));
    let b_drop: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::None, 5.0, 5.0)).unwrap();
    assert_eq!(b_drop.written, 0, "B hover must be dropped while A holds grab");

    // 2. Failed upgrade (`Cut` runs, then holder check fails -> `Resume` + `UpgradeFailed`).
    let state = d.dir.join("fail-upg.state");
    let wrapper = d.dir.join("fail-upg.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nexit 1\n",
            state.display(),
            state.display(),
            bin(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut asker = Client::connect(&d.socket, "asker").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let before_cut = seen.output.len();
    let _: UpgradeReply = asker
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }

    // The cut synthesized A's release into the PTY before handoff; after Resume, the program prints it.
    let want_cut_rel = hex(b"\x1b[<0;3;3m");
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_cut..], &want_cut_rel));
    let after_cut_rel = seen.output.len();

    // After Resume:
    // - A's held-button drag Move is dropped (`written: 0`);
    let a_stale_move: WrittenReply = a.request(mop(sa.handle, MouseAction::Move, MouseButton::Left, 4.0, 4.0)).unwrap();
    assert_eq!(a_stale_move.written, 0, "A held-button move after failed-upgrade cut must be dropped");
    // - B is free because the program already saw A's release; B's hover passes through!
    let b_hover: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::None, 6.0, 6.0)).unwrap();
    assert!(b_hover.written > 0, "B hover after failed-upgrade cut must pass through");
    // - A's real Release of Left is dropped (`written: 0`), so no second release reaches the program!
    let a_stale_rel: WrittenReply =
        a.request(mop(sa.handle, MouseAction::Release, MouseButton::Left, 4.0, 4.0)).unwrap();
    assert_eq!(a_stale_rel.written, 0, "A real release after failed-upgrade cut must be dropped (no second release)");

    // Wait for B's hover + sentinel to arrive, and assert NO stale drag or second release arrived.
    b.input(sb.handle, b"END1").unwrap();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[after_cut_rel..], &hex(b"END1")));
    let slice = &seen.output[after_cut_rel..];
    assert!(contains(slice, &hex(b"\x1b[<35;7;7M")), "B hover must reach program");
    assert!(!contains(slice, &hex(b"\x1b[<32;5;5M")), "A stale drag must not reach program");
    assert!(!contains(slice, &hex(b"\x1b[<0;5;5m")), "A duplicate release must not reach program");

    // A's next press succeeds and re-establishes a grab (dropping B's hover again).
    let a_press2: WrittenReply = a.request(mop(sa.handle, MouseAction::Press, MouseButton::Left, 3.0, 4.0)).unwrap();
    assert!(a_press2.written > 0);
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[after_cut_rel..], &hex(b"\x1b[<0;4;5M")));
    let b_drop2: WrittenReply = b.request(mop(sb.handle, MouseAction::Move, MouseButton::None, 7.0, 7.0)).unwrap();
    assert_eq!(b_drop2.written, 0, "B hover must be dropped again once A starts a new grab");

    // 3. Successful upgrade while A holds Left at (3, 4): cut synthesizes `\x1b[<0;4;5m` before
    //    handoff, and generation 2 observes it.
    let upg: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match obs.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart on successful upgrade, got {e}"),
        }
    }
    drop(obs);
    drop(a);
    drop(b);
    drop(asker);

    let mut obs2 = d.reconnect(&instance);
    obs2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(obs2.welcome.generation, Some(2));
    let _so2 = subscribe(&mut obs2, "m", Role::Watch, None);
    let mut seen2 = Seen::default();
    let want_upg_rel = String::from_utf8(hex(b"\x1b[<0;4;5m")).unwrap();
    // Replay through a VT viewer: a fast upgrade can subscribe mid-sequence so the prefix lands in
    // `REPAINT` (followed by its cursor/mode trailer) and the rest in `OUTPUT`.
    read_until(&mut obs2, &mut seen2, 10, |s| {
        plain(&viewer(80, 24, &s.bytes)).replace('\n', "").contains(&want_upg_rel)
    });
}

/// (1.9) Mouse tracking turned OFF and back ON in one `printf` (`\x1b[?1002l\x1b[?1002h`) clears
/// the active grab so no stale release is synthesized when the former holder unsubscribes.
#[test]
fn protocol_1_9_mouse_grab_off_on_in_one_read() {
    use std::process::Command;

    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });

    let d = Daemon::start();
    let go_fifo = d.dir.join("off-on-go.fifo");
    assert!(Command::new("mkfifo").arg(&go_fifo).status().unwrap().success());
    let script = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY\\n'; \
         read -r _ < '{}'; printf '\\033[?1002l\\033[?1002hAFTER\\n'; exec cat",
        go_fifo.display()
    );
    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs, "t", &["sh", "-c", &script], 80, 24);
    let _so = subscribe(&mut obs, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut holder = Client::connect(&d.socket, "holder").unwrap();
    let sh: SubscribeReply = holder.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let w: WrittenReply = holder.request(mop(sh.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert!(w.written > 0);

    // Emit `\x1b[?1002l\x1b[?1002hAFTER\n` in one write. Because tracking is still on after the
    // read, termd synthesizes the grab release at the reset edge, records `cut_released`, and
    // ends the grab so `holder`'s later real release and unsubscribe emit nothing further.
    let after_start = seen.output.len();
    std::fs::write(&go_fifo, b"go\n").unwrap();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"AFTER"));
    // Wait for `cat` to echo the release synthesized at the off+on hit, then confirm `holder`'s
    // real release is dropped (`written: 0`) and `unsubscribe` emits nothing further before CLEAN.
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[after_start..], b"\x1b[<0;3;3m"));
    let late_rel: WrittenReply =
        holder.request(mop(sh.handle, MouseAction::Release, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert_eq!(late_rel.written, 0, "holder's later real release must be dropped after off+on synthesized release");

    let before_unsub = seen.output.len();
    let _: Empty = holder.request(Op::Unsubscribe(HandleOnly { handle: sh.handle })).unwrap();
    let mut checker = Client::connect(&d.socket, "checker").unwrap();
    let sc: SubscribeReply = checker.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    checker.input(sc.handle, b"CLEAN").unwrap();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[before_unsub..], b"CLEAN"));
    assert!(
        !contains(&seen.output[before_unsub..], b"\x1b[<0;3;3m"),
        "off+on in one read must not emit a second release on unsubscribe: {:?}",
        String::from_utf8_lossy(&seen.output[before_unsub..])
    );
}

/// (1.9) Both a real `mouse` release and a synthesized `unsubscribe` release for held grab buttons
/// are accepted even when the terminal input queue is already full (`--input-buffer`), while a
/// second (non-held) release is still refused `input_full`.
#[test]
fn protocol_1_9_mouse_grab_release_past_input_max() {
    use std::process::Command;

    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });
    const BUFFER: u64 = 4096;
    let d = Daemon::start_with(&["--idle-exit", "0", "--input-buffer", &BUFFER.to_string()]);

    let fill_to_max = |c: &mut Client, handle: u32| {
        let refusals = |c: &mut Client| -> usize {
            let _: SyncReply = c.request(Op::Sync(HandleOnly { handle })).unwrap();
            c.take_backlog()
                .iter()
                .filter(|f| {
                    f.ty == ty::EVENT
                        && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { code, .. }) if code == code::INPUT_FULL)
                })
                .count()
        };
        let kib = [b'x'; 1024];
        for piece in [&kib[..], &kib[..1]] {
            let mut sent = 0usize;
            loop {
                c.input(handle, piece).unwrap();
                if refusals(c) == 1 {
                    break;
                }
                sent += piece.len();
                assert!(sent < 1 << 20, "unreading PTY accepted >1 MiB");
            }
        }
        // Confirm ordinary input is refused `input_full`.
        let key = Op::Key(Key { handle, code: "KeyZ".into(), key: "z".into(), text: "z".into(), ..Default::default() });
        assert_eq!(c.request::<WrittenReply>(key).unwrap_err().code(), Some(code::INPUT_FULL));
    };

    // 2a. Real release at full `input_max`: succeeds, clears grab, reaches program; second release
    //     for the now-unheld button is refused `input_full` (overshoot strictly bounded).
    let drain1 = d.dir.join("drain1.fifo");
    assert!(Command::new("mkfifo").arg(&drain1).status().unwrap().success());
    let script1 = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY\\n'; read -r _ < '{}'; exec cat",
        drain1.display()
    );
    let mut obs1 = Client::connect(&d.socket, "obs1").unwrap();
    obs1.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs1, "full-real", &["sh", "-c", &script1], 80, 24);
    let _so1 = subscribe(&mut obs1, "full-real", Role::Watch, None);
    let mut seen1 = Seen::default();
    read_until(&mut obs1, &mut seen1, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut a1 = Client::connect(&d.socket, "a1").unwrap();
    let sa1: SubscribeReply = a1.request(sub_req("full-real", Mode::None, Role::Attach, None, None)).unwrap();
    let p1: WrittenReply = a1.request(mop(sa1.handle, MouseAction::Press, MouseButton::Left, 2.0, 3.0)).unwrap();
    assert!(p1.written > 0);
    fill_to_max(&mut a1, sa1.handle);

    let r1: WrittenReply = a1.request(mop(sa1.handle, MouseAction::Release, MouseButton::Left, 2.0, 3.0)).unwrap();
    assert!(r1.written > 0, "real release for held grab button must succeed past input_max");
    let dup = a1.request::<WrittenReply>(mop(sa1.handle, MouseAction::Release, MouseButton::Left, 2.0, 3.0));
    assert_eq!(
        dup.unwrap_err().code(),
        Some(code::INPUT_FULL),
        "duplicate release after grab ended must obey input_max"
    );

    let before_drain1 = seen1.output.len();
    std::fs::write(&drain1, b"go\n").unwrap();
    read_until(&mut obs1, &mut seen1, 10, |s| contains(&s.output[before_drain1..], b"\x1b[<0;3;4m"));

    // 2b. Synthesized release on `unsubscribe` at full `input_max`: queued past `input_max` and
    //     reaches the program once it drains.
    let drain2 = d.dir.join("drain2.fifo");
    assert!(Command::new("mkfifo").arg(&drain2).status().unwrap().success());
    let script2 = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY\\n'; read -r _ < '{}'; exec cat",
        drain2.display()
    );
    let mut obs2 = Client::connect(&d.socket, "obs2").unwrap();
    obs2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs2, "full-synth", &["sh", "-c", &script2], 80, 24);
    let _so2 = subscribe(&mut obs2, "full-synth", Role::Watch, None);
    let mut seen2 = Seen::default();
    read_until(&mut obs2, &mut seen2, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut a2 = Client::connect(&d.socket, "a2").unwrap();
    let sa2: SubscribeReply = a2.request(sub_req("full-synth", Mode::None, Role::Attach, None, None)).unwrap();
    let p2: WrittenReply = a2.request(mop(sa2.handle, MouseAction::Press, MouseButton::Left, 4.0, 5.0)).unwrap();
    assert!(p2.written > 0);
    fill_to_max(&mut a2, sa2.handle);

    let _: Empty = a2.request(Op::Unsubscribe(HandleOnly { handle: sa2.handle })).unwrap();
    let before_drain2 = seen2.output.len();
    std::fs::write(&drain2, b"go\n").unwrap();
    read_until(&mut obs2, &mut seen2, 10, |s| contains(&s.output[before_drain2..], b"\x1b[<0;5;6m"));
}

/// (1.9) Scanner mode tracking & safe release on hit while tracking stays on:
/// 1. With `?1002` on and A grabbing, the program emitting `?1000l` (changing tracking level) does
///    NOT drop A's grab: B's moves are dropped inside the drag, A's real release reaches the
///    program exactly once, and A disconnecting afterwards sends nothing further.
/// 2. With `?1002` saved (`?1002s`) and on while A grabs, the program emitting `XTRESTORE`
///    (`?1002r`) leaves tracking on while triggering a scanner candidate hit: termd synthesizes
///    A's release immediately and records `cut_released`, so A's real release is dropped
///    (`written: 0`) and the program sees the release exactly once.
#[test]
fn protocol_1_9_mouse_grab_level_switch_and_xtrestore_safety() {
    use std::process::Command;

    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });
    let count_sub = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).filter(|w| *w == needle).count();

    let d = Daemon::start();

    // 1. 1002 on, A grabbing, program emits `?1000l`: grab stays intact, B move dropped, A release
    //    arrives once, A unsubscribe sends nothing further.
    let f1 = d.dir.join("lvl.fifo");
    assert!(Command::new("mkfifo").arg(&f1).status().unwrap().success());
    let script1 = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY\\n'; \
         read -r _ < '{}'; printf '\\033[?1000lAFTER\\n'; exec cat",
        f1.display()
    );
    let mut obs1 = Client::connect(&d.socket, "obs1").unwrap();
    obs1.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs1, "lvl", &["sh", "-c", &script1], 80, 24);
    let _so1 = subscribe(&mut obs1, "lvl", Role::Watch, None);
    let mut seen1 = Seen::default();
    read_until(&mut obs1, &mut seen1, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut a1 = Client::connect(&d.socket, "a1").unwrap();
    let mut b1 = Client::connect(&d.socket, "b1").unwrap();
    let sa1: SubscribeReply = a1.request(sub_req("lvl", Mode::None, Role::Attach, None, None)).unwrap();
    let sb1: SubscribeReply = b1.request(sub_req("lvl", Mode::None, Role::Attach, None, None)).unwrap();
    // Warm B's encoder under 1002+1006 without starting a grab.
    let bw: WrittenReply = b1.request(mop(sb1.handle, MouseAction::Press, MouseButton::WheelUp, 1.0, 1.0)).unwrap();
    assert!(bw.written > 0);
    // A grabs Left at (2, 2).
    let ap: WrittenReply = a1.request(mop(sa1.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert!(ap.written > 0);

    // Program emits `?1000lAFTER\n` (1002 stays on).
    let after1_start = seen1.output.len();
    std::fs::write(&f1, b"go\n").unwrap();
    read_until(&mut obs1, &mut seen1, 10, |s| contains(&s.bytes, b"AFTER"));

    // B's move inside A's drag MUST still be dropped (`written: 0`).
    let bm: WrittenReply = b1.request(mop(sb1.handle, MouseAction::Move, MouseButton::Left, 5.0, 5.0)).unwrap();
    assert_eq!(bm.written, 0, "B move must be dropped inside A's drag after ?1000l under ?1002");

    // A's real Release succeeds and reaches the program exactly once.
    let ar: WrittenReply = a1.request(mop(sa1.handle, MouseAction::Release, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert!(ar.written > 0, "A real release must succeed");
    // A unsubscribes (reply-ordered) followed by CLEAN sentinel: nothing further sent.
    let _: Empty = a1.request(Op::Unsubscribe(HandleOnly { handle: sa1.handle })).unwrap();
    b1.input(sb1.handle, b"CLEAN1").unwrap();
    read_until(&mut obs1, &mut seen1, 10, |s| contains(&s.output[after1_start..], b"CLEAN1"));
    let slice1 = &seen1.output[after1_start..];
    assert_eq!(
        count_sub(slice1, b"\x1b[<0;3;3m"),
        1,
        "A's release must reach program exactly once: {:?}",
        String::from_utf8_lossy(slice1)
    );
    assert!(
        !contains(slice1, b"\x1b[<32;6;6M"),
        "B's move must not reach program inside A's drag: {:?}",
        String::from_utf8_lossy(slice1)
    );

    // 2. XTRESTORE (`?1002r`) while tracking stays on: scanner candidate hit synthesizes A's
    //    release and records `cut_released`, so A's subsequent real release is dropped (`written: 0`)
    //    and the program sees the release exactly once.
    let f2 = d.dir.join("xtr.fifo");
    assert!(Command::new("mkfifo").arg(&f2).status().unwrap().success());
    let script2 = format!(
        "stty raw -echo; printf '\\033[?1002h\\033[?1006h\\033[?1002sREADY\\n'; \
         read -r _ < '{}'; printf '\\033[?1002rAFTER2\\n'; exec cat",
        f2.display()
    );
    let mut obs2 = Client::connect(&d.socket, "obs2").unwrap();
    obs2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs2, "xtr", &["sh", "-c", &script2], 80, 24);
    let _so2 = subscribe(&mut obs2, "xtr", Role::Watch, None);
    let mut seen2 = Seen::default();
    read_until(&mut obs2, &mut seen2, 10, |s| {
        contains(&s.bytes, b"READY") && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse))
    });

    let mut a2 = Client::connect(&d.socket, "a2").unwrap();
    let sa2: SubscribeReply = a2.request(sub_req("xtr", Mode::None, Role::Attach, None, None)).unwrap();
    let ap2: WrittenReply = a2.request(mop(sa2.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert!(ap2.written > 0);

    let after2_start = seen2.output.len();
    std::fs::write(&f2, b"go\n").unwrap();
    read_until(&mut obs2, &mut seen2, 10, |s| contains(&s.bytes, b"AFTER2"));
    read_until(&mut obs2, &mut seen2, 10, |s| contains(&s.output[after2_start..], b"\x1b[<0;3;3m"));

    // A's real Release must be dropped (`written: 0`) because termd already synthesized it on XTRESTORE.
    let ar2: WrittenReply = a2.request(mop(sa2.handle, MouseAction::Release, MouseButton::Left, 2.0, 2.0)).unwrap();
    assert_eq!(ar2.written, 0, "A's real release after XTRESTORE synthesized release must be dropped");
    let _: Empty = a2.request(Op::Unsubscribe(HandleOnly { handle: sa2.handle })).unwrap();
    let mut chk = Client::connect(&d.socket, "chk").unwrap();
    let schk: SubscribeReply = chk.request(sub_req("xtr", Mode::None, Role::Attach, None, None)).unwrap();
    chk.input(schk.handle, b"CLEAN2").unwrap();
    read_until(&mut obs2, &mut seen2, 10, |s| contains(&s.output[after2_start..], b"CLEAN2"));
    let slice2 = &seen2.output[after2_start..];
    assert_eq!(
        count_sub(slice2, b"\x1b[<0;3;3m"),
        1,
        "release must appear exactly once after XTRESTORE: {:?}",
        String::from_utf8_lossy(slice2)
    );
}

/// (1.9) `cut_released` is tracked per button: A holds Left and Right at a failed upgrade's cut;
/// after `Resume`, A presses and drags Middle, then releases Left, Middle, and Right. Pressing
/// Middle must NOT clear Left/Right from `cut_released`, so neither Left nor Right is released a
/// second time, while Middle's press, drag, and release all reach the program.
#[test]
fn protocol_1_9_cut_released_is_per_button() {
    use std::os::unix::fs::PermissionsExt;

    let hexdump = "stty raw -echo; printf '\\033[?1003h\\033[?1006hREADY\\n'; \
         while :; do b=$(dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); \
         [ -z \"$b\" ] && exit 0; printf '[%s]' \"$b\"; done";
    let hex = |bytes: &[u8]| -> Vec<u8> { bytes.iter().map(|b| format!("[{b:02x}]")).collect::<String>().into_bytes() };
    let mop = |handle, action, button, col, row| Op::Mouse(Mouse { handle, action, button, col, row, mods: vec![] });

    let d = Daemon::start();
    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(&mut obs, "mb", &["sh", "-c", hexdump], 80, 24);
    let _so = subscribe(&mut obs, "mb", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut a = Client::connect(&d.socket, "ptr-a").unwrap();
    let sa: SubscribeReply = a.request(sub_req("mb", Mode::None, Role::Attach, None, None)).unwrap();
    assert!(
        a.request::<WrittenReply>(mop(sa.handle, MouseAction::Press, MouseButton::Left, 2.0, 2.0)).unwrap().written > 0
    );
    assert!(
        a.request::<WrittenReply>(mop(sa.handle, MouseAction::Press, MouseButton::Right, 2.0, 2.0)).unwrap().written
            > 0
    );
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output, &hex(b"\x1b[<2;3;3M")));

    let state = d.dir.join("per-btn.state");
    let wrapper = d.dir.join("per-btn.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nexit 1\n",
            state.display(),
            state.display(),
            bin(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut asker = Client::connect(&d.socket, "asker").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let before_cut = seen.output.len();
    let _: UpgradeReply = asker
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }

    // Both Left and Right releases are synthesized at cut.
    read_until(&mut obs, &mut seen, 10, |s| {
        contains(&s.output[before_cut..], &hex(b"\x1b[<0;3;3m"))
            && contains(&s.output[before_cut..], &hex(b"\x1b[<2;3;3m"))
    });
    let after_cut = seen.output.len();

    // A presses and drags Middle (must succeed and must NOT clear Left/Right from cut_released).
    assert!(
        a.request::<WrittenReply>(mop(sa.handle, MouseAction::Press, MouseButton::Middle, 3.0, 3.0)).unwrap().written
            > 0
    );
    assert!(
        a.request::<WrittenReply>(mop(sa.handle, MouseAction::Move, MouseButton::Middle, 4.0, 4.0)).unwrap().written
            > 0,
        "dragging newly pressed Middle must succeed while Left/Right remain cut_released"
    );
    // A releases Left: MUST be dropped (`written: 0`), not sent a second time!
    let rel_left: WrittenReply = a.request(mop(sa.handle, MouseAction::Release, MouseButton::Left, 4.0, 4.0)).unwrap();
    assert_eq!(rel_left.written, 0, "Left release must still be dropped after pressing Middle");
    // A releases Middle: MUST succeed (`written > 0`).
    let rel_mid: WrittenReply = a.request(mop(sa.handle, MouseAction::Release, MouseButton::Middle, 4.0, 4.0)).unwrap();
    assert!(rel_mid.written > 0, "Middle release must reach program");
    // A releases Right: MUST also be dropped (`written: 0`).
    let rel_right: WrittenReply =
        a.request(mop(sa.handle, MouseAction::Release, MouseButton::Right, 4.0, 4.0)).unwrap();
    assert_eq!(rel_right.written, 0, "Right release must still be dropped after pressing Middle");

    a.input(sa.handle, b"END_PER_BTN").unwrap();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output[after_cut..], &hex(b"END_PER_BTN")));
    let slice = &seen.output[after_cut..];
    assert!(contains(slice, &hex(b"\x1b[<1;4;4M")), "Middle press must reach program");
    assert!(contains(slice, &hex(b"\x1b[<33;5;5M")), "Middle drag must reach program");
    assert!(contains(slice, &hex(b"\x1b[<1;5;5m")), "Middle release must reach program");
    assert!(!contains(slice, &hex(b"\x1b[<0;5;5m")), "Left must not be released a second time");
    assert!(!contains(slice, &hex(b"\x1b[<2;5;5m")), "Right must not be released a second time");
}

/// (1.9, feature `lease_recall`) Recall-only `take { transient: true, lease: L, recall: true }`:
/// - `recall: true` without `transient: true` or without `lease` returns `bad_request`;
/// - matching `last_lease` in the same generation re-grants (passing `if_vacant: true` after
///   automatic EOF reinstatement) and preserves `pre_lease_size`, `prior_owner`, and token;
/// - non-matching token, invalidated by another viewer's take, after `release`, and after a
///   generation change (both owned and vacant) all refuse with `no_lease` and touch nothing: no
///   resize, no owner change, no `role`/`owner`/`size` events;
/// - without `recall`, a stale `lease` still falls back to a fresh transient lease.
#[test]
fn protocol_1_9_take_recall_only_and_no_lease() {
    let d = Daemon::start();
    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let instance = obs.welcome.instance.clone().expect("instance");
    assert!(obs.welcome.features.iter().any(|f| f == "lease_recall"), "{:?}", obs.welcome.features);

    create(&mut obs, "t", &["sleep", "100"], 120, 35);
    let _so: SubscribeReply = obs.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    let mut obs_seen = Seen::default();
    read_until(&mut obs, &mut obs_seen, 5, |s| s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, .. })));

    // Assert no Role / Owner / Size events were emitted on `obs` (ordered via Ping barrier).
    let assert_no_events = |obs: &mut Client, what: &str| {
        let _: Empty = obs.request(Op::Ping).unwrap();
        let evs: Vec<Event> = obs
            .take_backlog()
            .into_iter()
            .filter(|f| f.ty == ty::EVENT)
            .filter_map(|f| serde_json::from_slice::<Event>(&f.payload).ok())
            .filter(|e| matches!(e, Event::Role { .. } | Event::Owner { .. } | Event::Size { .. }))
            .collect();
        assert!(evs.is_empty(), "{what}: unexpected events emitted: {evs:?}");
    };
    let owner_client = |c: &mut Client| -> Option<(String, bool)> {
        c.request::<ListReply>(Op::List)
            .unwrap()
            .terminals
            .into_iter()
            .find(|t| t.id == "t")
            .unwrap()
            .owner
            .map(|o| (o.client, o.transient))
    };

    // Wall A owns durably at 120x35.
    let mut wall = Client::connect(&d.socket, "wall-a").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let sw: SubscribeReply = wall.request(sub_req("t", Mode::None, Role::Own, None, None)).unwrap();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "wall-a"))
    });

    // 1. Validation: `recall: true` without `transient` or without `lease` -> `bad_request`.
    let mut b = Client::connect(&d.socket, "mux-b").unwrap();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    assert_eq!(
        b.request::<TakeReply>(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            recall: Some(true),
            ..Default::default()
        }))
        .unwrap_err()
        .code(),
        Some(code::BAD_REQUEST)
    );
    assert_eq!(
        b.request::<TakeReply>(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            recall: Some(true),
            ..Default::default()
        }))
        .unwrap_err()
        .code(),
        Some(code::BAD_REQUEST)
    );
    assert_eq!(term_size(&mut obs, "t"), (120, 35));
    assert_eq!(owner_client(&mut obs), Some(("wall-a".into(), false)));
    assert_no_events(&mut obs, "bad_request recall validation");

    // 2. B takes transient 48x28 (`tok1`), then drops (EOF -> Wall A automatically reinstated at
    //    120x35, `last_lease` saved).
    let tk1: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let tok1 = tk1.lease.expect("transient lease token");
    assert_eq!(term_size(&mut obs, "t"), (48, 28));
    obs_seen.events.clear();
    drop(b);
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    assert_eq!(owner_client(&mut obs), Some(("wall-a".into(), false)));

    // 3. Mismatch (wrong token): refuses `no_lease`, touches nothing, and leaves `last_lease`
    //    intact for the real token.
    let mut b2 = Client::connect(&d.socket, "mux-b2").unwrap();
    let sb2: SubscribeReply = b2.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let _ = obs.take_backlog();
    assert_eq!(
        b2.request::<TakeReply>(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(50),
            rows: Some(25),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some("00000000000000000000000000000000".into()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs, "t"), (120, 35));
    assert_eq!(owner_client(&mut obs), Some(("wall-a".into(), false)));
    assert_no_events(&mut obs, "wrong-token recall mismatch");

    // 4. Match: same-generation `recall: true` with `tok1` and `if_vacant: true` passes automatic
    //    reinstatement, re-grants `tok1`, resizes to 48x28, and preserves `pre_lease_size`/prior.
    let rec: TakeReply = b2
        .request(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(48),
            rows: Some(28),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some(tok1.clone()),
            recall: Some(true),
        }))
        .unwrap();
    assert_eq!(rec.lease.as_deref(), Some(tok1.as_str()));
    assert_eq!((rec.cols, rec.rows, rec.transient), (Some(48), Some(28), Some(true)));
    obs_seen.events.clear();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 48, rows: 28, .. }))
    });
    let _ = obs.take_backlog();

    // 4b. A transient owner recalling its own active token gets `no_lease` and touches nothing.
    assert_eq!(
        b2.request::<TakeReply>(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(60),
            rows: Some(25),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok1.clone()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs, "t"), (48, 28));
    assert_eq!(owner_client(&mut obs), Some(("mux-b2".into(), true)));
    assert_no_events(&mut obs, "transient owner recalling own active token");

    // 5. After explicit `release`: `last_lease` is cleared, so `recall: true` with `tok1` refuses
    //    `no_lease` without resizing or emitting events (pre_lease_size 120x35 + wall-a preserved!).
    let rel: ReleaseReply = b2.request(Op::Release(Release { handle: sb2.handle, restore: None })).unwrap();
    assert_eq!((rel.role, rel.cols, rel.rows), (Role::Attach, 120, 35));
    obs_seen.events.clear();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let _ = obs.take_backlog();
    // 5a. A durable owner sending `recall: true` gets `bad_request` and touches nothing.
    assert_eq!(
        wall.request::<TakeReply>(Op::Take(Take {
            handle: sw.handle,
            cols: Some(60),
            rows: Some(25),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok1.clone()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::BAD_REQUEST)
    );
    assert_eq!(term_size(&mut obs, "t"), (120, 35));
    assert_eq!(owner_client(&mut obs), Some(("wall-a".into(), false)));
    assert_no_events(&mut obs, "durable owner sending recall: true");
    assert_eq!(
        b2.request::<TakeReply>(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(48),
            rows: Some(28),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok1.clone()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs, "t"), (120, 35));
    assert_eq!(owner_client(&mut obs), Some(("wall-a".into(), false)));
    assert_no_events(&mut obs, "recall after explicit release");

    // 6. Invalidated by another viewer's explicit `take`: B2 takes transiently (`tok2`) and drops,
    //    then viewer C explicitly takes durably at 90x30 -> B3's `recall: true` with `tok2`
    //    refuses `no_lease` (even without `if_vacant`) and touches nothing!
    let tk2: TakeReply = b2
        .request(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(55),
            rows: Some(26),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let tok2 = tk2.lease.expect("tok2");
    obs_seen.events.clear();
    drop(b2);
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });

    let mut c = Client::connect(&d.socket, "viewer-c").unwrap();
    let sc: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Own, None, Some((90, 30)))).unwrap();
    obs_seen.events.clear();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 90, rows: 30, .. }))
    });
    let _ = obs.take_backlog();

    let mut b3 = Client::connect(&d.socket, "mux-b3").unwrap();
    let sb3: SubscribeReply = b3.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    assert_eq!(
        b3.request::<TakeReply>(Op::Take(Take {
            handle: sb3.handle,
            cols: Some(55),
            rows: Some(26),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok2.clone()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs, "t"), (90, 30));
    assert_eq!(owner_client(&mut obs), Some(("viewer-c".into(), false)));
    assert_no_events(&mut obs, "recall invalidated by viewer-c take");

    // Without `recall: true`, a stale lease STILL falls back to a fresh transient lease (new token).
    let fresh: TakeReply = b3
        .request(Op::Take(Take {
            handle: sb3.handle,
            cols: Some(52),
            rows: Some(24),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok2.clone()),
            recall: None,
        }))
        .unwrap();
    let tok3 = fresh.lease.expect("fresh token");
    assert_ne!(tok3, tok2, "without recall: true, stale lease must fall back to a fresh transient lease");
    assert_eq!(term_size(&mut obs, "t"), (52, 24));

    // 7. Generation changed (`Op::Upgrade`, gen 1 -> 2): `recall: true` with `tok3` refuses
    //    `no_lease` both when owned and when vacant, touching nothing.
    let upg: UpgradeReply = obs.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match obs.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart, got {e}"),
        }
    }
    drop(obs);
    drop(wall);
    drop(c);
    drop(b3);

    let mut obs2 = d.reconnect(&instance);
    obs2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(obs2.welcome.generation, Some(2));
    assert_eq!(term_size(&mut obs2, "t"), (90, 30));
    let _so2: SubscribeReply = obs2.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    let mut obs2_seen = Seen::default();
    read_until(&mut obs2, &mut obs2_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, .. }))
    });

    // 7a. Generation changed while vacant: STILL refuses `no_lease` (never takes afresh!).
    let mut b4 = Client::connect(&d.socket, "mux-b4").unwrap();
    let sb4: SubscribeReply = b4.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let _ = obs2.take_backlog();
    assert_eq!(
        b4.request::<TakeReply>(Op::Take(Take {
            handle: sb4.handle,
            cols: Some(52),
            rows: Some(24),
            if_vacant: None,
            transient: Some(true),
            lease: Some(tok3.clone()),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs2, "t"), (90, 30));
    assert_eq!(owner_client(&mut obs2), None);
    assert_no_events(&mut obs2, "recall after generation change (vacant)");

    // 7b. Generation changed while another viewer owns: refuses `no_lease` and touches nothing.
    let mut c2 = Client::connect(&d.socket, "viewer-c2").unwrap();
    let _sc2: SubscribeReply = c2.request(sub_req("t", Mode::None, Role::Own, None, None)).unwrap();
    obs2_seen.events.clear();
    read_until(&mut obs2, &mut obs2_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: Some(o), .. } if o.client == "viewer-c2"))
    });
    let _ = obs2.take_backlog();
    assert_eq!(
        b4.request::<TakeReply>(Op::Take(Take {
            handle: sb4.handle,
            cols: Some(52),
            rows: Some(24),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some(tok3),
            recall: Some(true),
        }))
        .unwrap_err()
        .code(),
        Some(code::NO_LEASE)
    );
    assert_eq!(term_size(&mut obs2, "t"), (90, 30));
    assert_eq!(owner_client(&mut obs2), Some(("viewer-c2".into(), false)));
    assert_no_events(&mut obs2, "recall after generation change (owned)");
    let _ = sc;
}

/// (1.9) `WELCOME.conn`, per-terminal monotonic `owner_seq`, and cut `reason: "upgrade"`:
/// - `WELCOME.conn` equals `OwnerInfo.conn` and `WriterInfo.conn` for the same connection.
/// - `owner_seq` starts at 1 per brain (independently per terminal) and strictly increments by 1
///   on every observable ownership transition: `subscribe own`, `take` (vacant, takeover, recall,
///   transient->durable), `release`, durable `unsubscribe`/`Detach`, transient EOF/unsubscribe
///   restore (both vacant and `prior_owner` reinstatement), and upgrade cut (carrying
///   `reason: "upgrade"`, absent on all other transitions).
/// - Does NOT increment on `send_state` (`subscribe` as `watch`/`attach`), self re-take (durable
///   or transient), `resize`, non-owner leave, refused `take`, or a cut with no active lease.
/// - `SubscribeReply.owner_seq`, `TakeReply.owner_seq`, and `ReleaseReply.owner_seq` equal the
///   matching `EVENT owner.owner_seq`.
/// - After `g3d upgrade`, both `WELCOME.conn` and `owner_seq` restart at 1 in generation 2.
#[test]
fn welcome_conn_and_owner_seq_across_transitions_cut_and_upgrade() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--upgrade-deadline",
        "30",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let mut sf = follow_status(&d);

    let mut obs = Client::connect(&d.socket, "observer").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let obs_conn = obs.welcome.conn.expect("WELCOME.conn");
    assert!(obs_conn >= 1);
    let instance = obs.welcome.instance.clone().expect("instance");
    assert_eq!(obs.welcome.generation, Some(1));

    let t = create(&mut obs, "t", &["sh", "-c", "printf READY; exec cat"], 100, 30);
    let so: SubscribeReply = obs.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(so.owner_seq, Some(1), "owner_seq starts at 1; watch subscribe does not increment");

    let drain_owner_events = |c: &mut Client, handle: u32| -> Vec<(Option<OwnerInfo>, Option<u64>, Option<String>)> {
        let _: SyncReply = c.request(Op::Sync(HandleOnly { handle })).unwrap();
        c.take_backlog()
            .into_iter()
            .filter(|f| f.ty == ty::EVENT && f.stream == handle)
            .filter_map(|f| serde_json::from_slice::<Event>(&f.payload).ok())
            .filter_map(|e| match e {
                Event::Owner { owner, owner_seq, reason } => Some((owner, owner_seq, reason)),
                _ => None,
            })
            .collect()
    };

    // Initial `send_state` on watch subscribe reports vacant at owner_seq 1, reason None.
    let evs = drain_owner_events(&mut obs, t.handle);
    assert_eq!(evs, vec![(None, Some(1), None)]);

    // `attach` subscribe does not increment owner_seq; `send_state` also reports 1.
    let mut b = Client::connect(&d.socket, "peer-b").unwrap();
    b.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let b_conn = b.welcome.conn.expect("b WELCOME.conn");
    assert_ne!(b_conn, obs_conn);
    let sb: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    assert_eq!(sb.owner_seq, Some(1));
    assert_eq!(drain_owner_events(&mut b, t.handle), vec![(None, Some(1), None)]);
    assert!(drain_owner_events(&mut obs, t.handle).is_empty(), "attach subscribe emits no EVENT owner to others");

    // 1. `subscribe own` increments 1 -> 2; `WELCOME.conn` matches `OwnerInfo.conn` & `WriterInfo.conn`.
    let mut a = Client::connect(&d.socket, "wall-a").unwrap();
    a.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let a_conn = a.welcome.conn.expect("a WELCOME.conn");
    assert_ne!(a_conn, obs_conn);
    assert_ne!(a_conn, b_conn);
    let sa: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Own, None, Some((120, 35)))).unwrap();
    assert_eq!(sa.owner_seq, Some(2));
    let want_a = OwnerInfo { conn: a_conn, client: "wall-a".into(), transient: false };
    assert_eq!(drain_owner_events(&mut a, t.handle), vec![(Some(want_a.clone()), Some(2), None)]);
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_a.clone()), Some(2), None)]);
    let _ = drain_owner_events(&mut b, t.handle);

    let list_owner = obs.request::<ListReply>(Op::List).unwrap().terminals[0].owner.clone();
    assert_eq!(list_owner, Some(want_a.clone()));
    let st_owner = obs.request::<StatusReply>(Op::Status).unwrap().status.terminals[0].owner.clone();
    assert_eq!(st_owner, Some(want_a.clone()));

    // `WELCOME.conn` matches `WriterInfo.conn` for both `a` and `b`.
    let mut obs_seen = Seen::default();
    a.input(sa.handle, b"hi").unwrap();
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa.handle })).unwrap();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events
            .iter()
            .any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.conn == a_conn && w.client == "wall-a"))
    });
    let st_writer = obs.request::<StatusReply>(Op::Status).unwrap().status.terminals[0].last_writer.clone();
    assert_eq!(st_writer, Some(WriterInfo { conn: a_conn, client: "wall-a".into() }));

    obs_seen.events.clear();
    b.input(sb.handle, b"yo").unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events
            .iter()
            .any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.conn == b_conn && w.client == "peer-b"))
    });
    let _ = drain_owner_events(&mut obs, t.handle);

    // 2. `resize`, durable self re-take (with and without resize), `send_state` on new watch, and
    //    refused `if_vacant` take do NOT increment `owner_seq` (stays 2) and emit no `EVENT owner`.
    let _: Empty = a.request(Op::Resize(Resize { handle: sa.handle, cols: 122, rows: 36 })).unwrap();
    let tk_noop: TakeReply = a.request(Op::Take(Take { handle: sa.handle, ..Default::default() })).unwrap();
    assert_eq!(tk_noop.owner_seq, Some(2));
    let tk_noop_sz: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(120), rows: Some(35), ..Default::default() })).unwrap();
    assert_eq!(tk_noop_sz.owner_seq, Some(2));
    let err = wire_err(
        b.request::<TakeReply>(Op::Take(Take { handle: sb.handle, if_vacant: Some(true), ..Default::default() }))
            .unwrap_err(),
    );
    assert_eq!(err.code, code::OWNED);
    assert_eq!(err.owner, Some(want_a.clone()));
    assert!(
        drain_owner_events(&mut obs, t.handle).is_empty(),
        "resize / self re-take / refused take must not emit owner"
    );

    let mut w2 = Client::connect(&d.socket, "watch-2").unwrap();
    w2.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let sw2: SubscribeReply = w2.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(sw2.owner_seq, Some(2));
    assert_eq!(drain_owner_events(&mut w2, t.handle), vec![(Some(want_a.clone()), Some(2), None)]);
    let _: Empty = w2.request(Op::Unsubscribe(HandleOnly { handle: sw2.handle })).unwrap();
    drop(w2);
    assert!(drain_owner_events(&mut obs, t.handle).is_empty());

    // 3. Transient `take` (b over a) increments 2 -> 3; reply `owner_seq` == `EVENT owner.owner_seq`.
    let _ = drain_owner_events(&mut b, t.handle);
    let tk_b: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_b.owner_seq, Some(3));
    let want_b_tr = OwnerInfo { conn: b_conn, client: "peer-b".into(), transient: true };
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_b_tr.clone()), Some(3), None)]);
    assert_eq!(drain_owner_events(&mut b, t.handle), vec![(Some(want_b_tr.clone()), Some(3), None)]);

    // Transient self re-take and resize do NOT increment (stays 3).
    let tk_b_self: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(29),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_b_self.owner_seq, Some(3));
    let _: Empty = b.request(Op::Resize(Resize { handle: sb.handle, cols: 52, rows: 30 })).unwrap();
    assert!(drain_owner_events(&mut obs, t.handle).is_empty());

    // 4. Transient -> durable self-promotion is an observable owner change (`transient: true -> false`), 3 -> 4.
    let tk_promo: TakeReply = b.request(Op::Take(Take { handle: sb.handle, ..Default::default() })).unwrap();
    assert_eq!(tk_promo.owner_seq, Some(4));
    let want_b_dur = OwnerInfo { conn: b_conn, client: "peer-b".into(), transient: false };
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_b_dur.clone()), Some(4), None)]);
    assert_eq!(drain_owner_events(&mut b, t.handle), vec![(Some(want_b_dur), Some(4), None)]);

    // 5. Durable `release` increments 4 -> 5; `ReleaseReply.owner_seq` == `EVENT owner.owner_seq`.
    let rel_b: ReleaseReply = b.request(Op::Release(Release { handle: sb.handle, restore: None })).unwrap();
    assert_eq!(rel_b.owner_seq, Some(5));
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(None, Some(5), None)]);
    assert_eq!(drain_owner_events(&mut b, t.handle), vec![(None, Some(5), None)]);

    // 6. Durable `take` from vacant increments 5 -> 6.
    let tk_a: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(120), rows: Some(35), ..Default::default() })).unwrap();
    assert_eq!(tk_a.owner_seq, Some(6));
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_a.clone()), Some(6), None)]);

    // 7. Durable `unsubscribe` of owner increments 6 -> 7; non-owner `unsubscribe` does NOT increment.
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(None, Some(7), None)]);

    let _: Empty = b.request(Op::Unsubscribe(HandleOnly { handle: sb.handle })).unwrap();
    assert!(drain_owner_events(&mut obs, t.handle).is_empty(), "non-owner unsubscribe must not increment");
    let sb2: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    assert_eq!(sb2.owner_seq, Some(7));
    let _ = drain_owner_events(&mut b, t.handle);

    // 8. Durable `Detach` (EOF) of owner increments 7 -> 8 -> 9; non-owner `Detach` does NOT increment.
    let mut d_own = Client::connect(&d.socket, "durable-eof").unwrap();
    d_own.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let d_own_conn = d_own.welcome.conn.expect("d_own conn");
    let sd_own: SubscribeReply = d_own.request(sub_req("t", Mode::None, Role::Own, None, None)).unwrap();
    assert_eq!(sd_own.owner_seq, Some(8));
    let want_d = OwnerInfo { conn: d_own_conn, client: "durable-eof".into(), transient: false };
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_d), Some(8), None)]);

    obs_seen.events.clear();
    drop(d_own);
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, owner_seq: Some(9), reason: None }))
    });
    let owner_evs: Vec<_> = obs_seen.events.iter().filter(|e| matches!(e, Event::Owner { .. })).collect();
    assert_eq!(owner_evs, vec![&Event::Owner { owner: None, owner_seq: Some(9), reason: None }]);

    let mut d_att = Client::connect(&d.socket, "attach-eof").unwrap();
    d_att.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let sd_att: SubscribeReply = d_att.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    assert_eq!(sd_att.owner_seq, Some(9));
    drop(d_att);
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|ti| ti.id == "t" && ti.subscribers.iter().all(|s| s.client != "attach-eof"))
    });
    assert!(drain_owner_events(&mut obs, t.handle).is_empty(), "non-owner Detach must not increment");

    // 9. Transient EOF restore to vacant (no prior owner) increments 9 -> 10 -> 11.
    let mut t_vac = Client::connect(&d.socket, "tr-vac").unwrap();
    t_vac.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut tv_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    tv_req.transient = Some(true);
    let stv: SubscribeReply = t_vac.request(Op::Subscribe(tv_req)).unwrap();
    assert_eq!(stv.owner_seq, Some(10));
    let _ = drain_owner_events(&mut obs, t.handle);
    obs_seen.events.clear();
    drop(t_vac);
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Owner { owner: None, owner_seq: Some(11), reason: None }))
    });

    // 10. Transient EOF restore WITH `prior_owner` reinstatement increments 11 -> 12 -> 13 -> 14.
    let sa2: SubscribeReply = a.request(sub_req("t", Mode::None, Role::Own, None, Some((120, 35)))).unwrap();
    assert_eq!(sa2.owner_seq, Some(12));
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_a.clone()), Some(12), None)]);

    let mut t_eof = Client::connect(&d.socket, "tr-eof").unwrap();
    t_eof.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut te_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    te_req.transient = Some(true);
    let ste: SubscribeReply = t_eof.request(Op::Subscribe(te_req)).unwrap();
    assert_eq!(ste.owner_seq, Some(13));
    let tok = ste.lease.expect("transient lease token");
    let _ = drain_owner_events(&mut obs, t.handle);

    obs_seen.events.clear();
    drop(t_eof);
    read_until(&mut obs, &mut obs_seen, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
    });
    let owner_evs: Vec<_> = obs_seen.events.iter().filter(|e| matches!(e, Event::Owner { .. })).collect();
    assert_eq!(
        owner_evs,
        vec![&Event::Owner { owner: Some(want_a.clone()), owner_seq: Some(14), reason: None }],
        "transient EOF reinstating prior_owner must increment once"
    );

    // 11. Recall (`subscribe`) + transient `unsubscribe` reinstating `prior_owner` increments 14 -> 15 -> 16.
    let mut t_unsub = Client::connect(&d.socket, "tr-unsub").unwrap();
    t_unsub.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut tu_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    tu_req.transient = Some(true);
    tu_req.if_vacant = Some(true);
    tu_req.lease = Some(tok);
    let stu: SubscribeReply = t_unsub.request(Op::Subscribe(tu_req)).unwrap();
    assert_eq!(stu.owner_seq, Some(15));
    let _ = drain_owner_events(&mut obs, t.handle);

    let _: Empty = t_unsub.request(Op::Unsubscribe(HandleOnly { handle: stu.handle })).unwrap();
    drop(t_unsub);
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_a.clone()), Some(16), None)]);

    // 12. Transient `release` reinstating `prior_owner` increments 16 -> 17 -> 18, matching reply & event.
    let tk_b2: TakeReply = b
        .request(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_b2.owner_seq, Some(17));
    let _ = drain_owner_events(&mut obs, t.handle);
    let _ = drain_owner_events(&mut b, t.handle);

    let rel_b2: ReleaseReply = b.request(Op::Release(Release { handle: sb2.handle, restore: None })).unwrap();
    assert_eq!(rel_b2.owner_seq, Some(18));
    assert_eq!(drain_owner_events(&mut obs, t.handle), vec![(Some(want_a.clone()), Some(18), None)]);
    assert_eq!(drain_owner_events(&mut b, t.handle), vec![(Some(want_a.clone()), Some(18), None)]);

    // 13. `owner_seq` is per-terminal: a second terminal `"t2"` starts at 1 and doesn't affect `"t"`.
    let t2 = create(&mut obs, "t2", &["sleep", "100"], 80, 24);
    let so_t2: SubscribeReply = obs.request(sub_req("t2", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(so_t2.owner_seq, Some(1));
    assert_eq!(drain_owner_events(&mut obs, t2.handle), vec![(None, Some(1), None)]);
    let sb_t2: SubscribeReply = b.request(sub_req("t2", Mode::None, Role::Own, None, None)).unwrap();
    assert_eq!(sb_t2.owner_seq, Some(2));
    assert_eq!(
        drain_owner_events(&mut obs, t2.handle),
        vec![(Some(OwnerInfo { conn: b_conn, client: "peer-b".into(), transient: false }), Some(2), None)]
    );
    assert!(drain_owner_events(&mut obs, t.handle).is_empty());

    // 14. Upgrade cut (`TermOp::Cut`) with active transient lease increments 18 -> 19 -> 20 ONCE and
    //     sets `reason: Some("upgrade")`. A second cut with NO active lease emits nothing & stays 20.
    let tk_cut: TakeReply = b
        .request(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(48),
            rows: Some(28),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(tk_cut.owner_seq, Some(19));
    let _ = drain_owner_events(&mut obs, t.handle);
    let _ = drain_owner_events(&mut b, t.handle);

    struct ReleaseGuard {
        fd: std::fs::File,
        sent: bool,
    }
    impl ReleaseGuard {
        fn go(&mut self) {
            if !self.sent {
                self.sent = true;
                let _ = self.fd.write_all(b"go\n");
            }
        }
    }
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            self.go();
        }
    }

    let run_failed_cut = |d: &Daemon, tag: &str| -> (Client, std::fs::File, ReleaseGuard) {
        let mut asker = Client::connect(&d.socket, &format!("upgrader-{tag}")).unwrap();
        asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let entered = d.dir.join(format!("seq-cut-entered-{tag}.fifo"));
        let release = d.dir.join(format!("seq-cut-release-{tag}.fifo"));
        let state = d.dir.join(format!("seq-cut-trial-{tag}"));
        for p in [&entered, &release] {
            assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success());
        }
        let mut entered_fd = std::fs::OpenOptions::new().read(true).write(true).open(&entered).unwrap();
        let release_fd = std::fs::OpenOptions::new().read(true).write(true).open(&release).unwrap();
        let guard = ReleaseGuard { fd: release_fd, sent: false };
        let wrapper = d.dir.join(format!("seq-cut-gate-{tag}.sh"));
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nprintf 'cut\\n' > '{}'\nline=\nwhile [ \"$line\" != go ]; do\n  read -r line < '{}' || true\ndone\nexit 1\n",
                state.display(),
                state.display(),
                bin(),
                entered.display(),
                release.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _: UpgradeReply = asker
            .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
            .unwrap();
        let mut pfds = [rustix::event::PollFd::new(&entered_fd, rustix::event::PollFlags::IN)];
        let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
        assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1);
        let mut mark = [0u8; 4];
        entered_fd.read_exact(&mut mark).unwrap();
        assert_eq!(&mark, b"cut\n");
        (asker, entered_fd, guard)
    };
    let finish_failed_cut = |mut asker: Client, mut guard: ReleaseGuard| {
        guard.go();
        loop {
            let f = asker.next_frame().unwrap();
            if f.stream == 0
                && f.ty == ty::EVENT
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
            {
                break;
            }
        }
    };

    {
        let (asker, _entered_fd, release_fd) = run_failed_cut(&d, "reinst");
        let mut b_seen = Seen::default();
        obs_seen.events.clear();
        read_until(&mut obs, &mut obs_seen, 5, |s| {
            s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
        });
        let obs_owner_evs: Vec<_> = obs_seen.events.iter().filter(|e| matches!(e, Event::Owner { .. })).collect();
        assert_eq!(
            obs_owner_evs,
            vec![&Event::Owner { owner: Some(want_a.clone()), owner_seq: Some(20), reason: Some("upgrade".into()) }],
            "cut must increment owner_seq exactly once and set reason: upgrade"
        );
        read_until(&mut b, &mut b_seen, 5, |s| {
            s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
        });
        let r_pos = b_seen
            .events
            .iter()
            .position(|e| *e == Event::Role { role: Role::Attach, reason: Some("upgrade".into()) })
            .unwrap();
        let o_pos = b_seen
            .events
            .iter()
            .position(|e| {
                *e == Event::Owner { owner: Some(want_a.clone()), owner_seq: Some(20), reason: Some("upgrade".into()) }
            })
            .unwrap();
        let s_pos = b_seen.events.iter().position(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. })).unwrap();
        assert!(r_pos < o_pos && o_pos < s_pos);
        finish_failed_cut(asker, release_fd);
    }

    // Cut with NO active lease (only durable owner `a`) does NOT increment `owner_seq`.
    let _ = drain_owner_events(&mut obs, t.handle);
    {
        let (asker, _entered_fd, release_fd) = run_failed_cut(&d, "nolease");
        finish_failed_cut(asker, release_fd);
    }
    assert!(drain_owner_events(&mut obs, t.handle).is_empty(), "cut without transient lease must not emit owner");
    let mut chk = Client::connect(&d.socket, "chk").unwrap();
    let max_gen1_conn = chk.welcome.conn.expect("chk conn");
    assert!(max_gen1_conn > 5, "expected many conns in gen 1, got {max_gen1_conn}");
    let schk: SubscribeReply = chk.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(schk.owner_seq, Some(20));

    // 15. Real `g3d upgrade` (generation 1 -> 2): `WELCOME.conn` and `owner_seq` restart at 1.
    let upg: UpgradeReply = obs.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match obs.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart, got {e}"),
        }
    }
    drop(obs);
    drop(a);
    drop(b);
    drop(chk);
    drop(sf);

    let mut after = d.reconnect(&instance);
    assert_eq!(after.welcome.generation, Some(2));
    let after_conn = after.welcome.conn.expect("gen 2 WELCOME.conn");
    assert!(
        (1..max_gen1_conn).contains(&after_conn),
        "WELCOME.conn restarts small in the new brain: got {after_conn}, gen 1 reached {max_gen1_conn}"
    );
    let sa_after: SubscribeReply = after.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(sa_after.owner_seq, Some(1), "owner_seq restarts at 1 in the new brain");
    assert_eq!(drain_owner_events(&mut after, t.handle), vec![(None, Some(1), None)]);

    // 16. Upgrade cut with NO `prior_owner` (vacant restore) increments 1 -> 2 -> 3 with `reason: "upgrade"`.
    let mut after_tr = Client::connect(&d.socket, "gen2-tr").unwrap();
    after_tr.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let after_tr_conn = after_tr.welcome.conn.expect("gen 2 tr WELCOME.conn");
    assert!(
        after_tr_conn > after_conn && after_tr_conn < max_gen1_conn,
        "gen 2 conn ids restart below gen 1 max and advance: {after_conn} -> {after_tr_conn} (gen 1 max {max_gen1_conn})"
    );
    let mut tr_req = sub_1_9("t", Mode::None, Role::Own, None, Some((48, 28)));
    tr_req.transient = Some(true);
    let str_rep: SubscribeReply = after_tr.request(Op::Subscribe(tr_req)).unwrap();
    assert_eq!(str_rep.owner_seq, Some(2));
    let _ = drain_owner_events(&mut after, t.handle);
    {
        let (asker, _entered_fd, release_fd) = run_failed_cut(&d, "vacant");
        let mut after_seen = Seen::default();
        read_until(&mut after, &mut after_seen, 5, |s| {
            s.events.iter().any(|e| matches!(e, Event::Size { cols: 120, rows: 35, .. }))
        });
        let owner_evs: Vec<_> = after_seen.events.iter().filter(|e| matches!(e, Event::Owner { .. })).collect();
        assert_eq!(
            owner_evs,
            vec![&Event::Owner { owner: None, owner_seq: Some(3), reason: Some("upgrade".into()) }],
            "vacant cut must increment owner_seq once and set reason: upgrade"
        );
        finish_failed_cut(asker, release_fd);
    }
    let _ = so_t2;
}

/// (1.9) Backward compatibility for `WELCOME.conn`, `owner_seq`, and `EVENT owner.reason`:
/// - Old 1.8 / pre-change JSON payloads omitting the new optional fields decode cleanly into
///   `g3d_wire` types with `None` and re-encode without them.
/// - A 1.8 client (`HELLO.proto = [1, 8]`) whose reply/event structs know nothing about `conn`,
///   `owner_seq`, or `reason` interoperates cleanly with the live 1.9 daemon.
#[test]
fn protocol_1_9_old_shape_decoding_and_1_8_client_compat() {
    use serde::Deserialize;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    // 1. New `g3d_wire` types decode old-shape payloads omitting `conn`, `owner_seq`, `reason`.
    let w: Welcome =
        serde_json::from_str(r#"{"proto":[1,8],"daemon":"d","engine":"e","features":["raw"],"max_frame":1024}"#)
            .unwrap();
    assert_eq!(w.conn, None);
    assert!(!serde_json::to_string(&w).unwrap().contains("conn"));

    let sr: SubscribeReply = serde_json::from_str(r#"{"handle":7,"role":"own","seq":3,"cols":80,"rows":24}"#).unwrap();
    assert_eq!(sr.owner_seq, None);
    assert!(!serde_json::to_string(&sr).unwrap().contains("owner_seq"));

    let tr: TakeReply = serde_json::from_str(r#"{"role":"own"}"#).unwrap();
    assert_eq!(tr.owner_seq, None);
    assert!(!serde_json::to_string(&tr).unwrap().contains("owner_seq"));

    let rr: ReleaseReply = serde_json::from_str(r#"{"role":"attach","cols":80,"rows":24}"#).unwrap();
    assert_eq!(rr.owner_seq, None);
    assert!(!serde_json::to_string(&rr).unwrap().contains("owner_seq"));

    let ev_null: Event = serde_json::from_str(r#"{"ev":"owner","owner":null}"#).unwrap();
    assert_eq!(ev_null, Event::Owner { owner: None, owner_seq: None, reason: None });
    assert_eq!(serde_json::to_string(&ev_null).unwrap(), r#"{"ev":"owner","owner":null}"#);

    let ev_owned: Event =
        serde_json::from_str(r#"{"ev":"owner","owner":{"conn":4,"client":"old","transient":false}}"#).unwrap();
    assert_eq!(
        ev_owned,
        Event::Owner {
            owner: Some(OwnerInfo { conn: 4, client: "old".into(), transient: false }),
            owner_seq: None,
            reason: None,
        }
    );
    let re = serde_json::to_string(&ev_owned).unwrap();
    assert!(!re.contains("owner_seq") && !re.contains("reason"), "unexpected fields: {re}");

    // 2. Old-shape client structs (ignoring unknown fields) interoperate with the live 1.9 daemon.
    #[derive(Deserialize)]
    struct OldWelcome {
        proto: [u32; 2],
        max_frame: u64,
    }
    #[derive(Deserialize)]
    struct OldSubReply {
        handle: u32,
        role: Role,
        cols: u16,
        rows: u16,
    }
    #[derive(Deserialize)]
    struct OldTakeReply {
        role: Role,
    }
    #[derive(Deserialize)]
    struct OldReleaseReply {
        role: Role,
        cols: u16,
        rows: u16,
    }
    #[derive(Deserialize)]
    struct OldOwnerEv {
        ev: String,
        owner: Option<OwnerInfo>,
    }

    let d = Daemon::start();
    let mut ctl = d.client();
    create(&mut ctl, "t", &["sleep", "100"], 80, 24);

    let mut s = UnixStream::connect(&d.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut dec = FrameDecoder::default();
    let mut buf = [0u8; 4096];
    let mut next = |s: &mut UnixStream| -> Frame {
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "unexpected EOF");
            dec.feed(&buf[..n]);
        }
    };

    s.write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: [1, 8], client: "old-1.8".into() })).unwrap();
    let wf = next(&mut s);
    assert_eq!(wf.ty, ty::WELCOME);
    let ow: OldWelcome = serde_json::from_slice(&wf.payload).unwrap();
    assert_eq!(ow.proto, PROTO);
    assert!(ow.max_frame > 0);
    // Live WELCOME actually carries `conn`.
    let nw: Welcome = serde_json::from_slice(&wf.payload).unwrap();
    assert!(nw.conn.is_some());

    let sub = Request { req: 1, op: sub_req("t", Mode::None, Role::Attach, None, None) };
    s.write_all(&frame::encode_json(ty::REQUEST, 0, &sub)).unwrap();
    let rf = next(&mut s);
    assert_eq!(rf.ty, ty::REPLY);
    let osr: OldSubReply = serde_json::from_slice(&rf.payload).unwrap();
    assert_eq!((osr.role, osr.cols, osr.rows), (Role::Attach, 80, 24));

    // Read until initial `EVENT owner` arrives and decode with old shape.
    loop {
        let f = next(&mut s);
        if f.ty == ty::EVENT && f.stream == osr.handle {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            if v["ev"] == "owner" {
                let oe: OldOwnerEv = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(oe.ev, "owner");
                assert_eq!(oe.owner, None);
                break;
            }
        }
    }

    let tk = Request { req: 2, op: Op::Take(Take { handle: osr.handle, ..Default::default() }) };
    s.write_all(&frame::encode_json(ty::REQUEST, 0, &tk)).unwrap();
    loop {
        let f = next(&mut s);
        if f.ty == ty::REPLY {
            let otr: OldTakeReply = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(otr.role, Role::Own);
            break;
        }
    }

    let rel = Request { req: 3, op: Op::Release(Release { handle: osr.handle, restore: None }) };
    s.write_all(&frame::encode_json(ty::REQUEST, 0, &rel)).unwrap();
    loop {
        let f = next(&mut s);
        if f.ty == ty::REPLY {
            let orr: OldReleaseReply = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!((orr.role, orr.cols, orr.rows), (Role::Attach, 80, 24));
            break;
        }
    }
}

/// Live `upgrade` must not wait a fixed 1 s on idle connections that never read or close (such as
/// a `mode: none` input subscriber or a connection left idle after `WELCOME`): once `ERROR restart`
/// is flushed into each socket buffer and `SHUT_WR` is sent, the old brain exits immediately and
/// generation 2 serves far below 1 s while the idle peers can still read `ERROR restart` afterwards.
#[test]
fn upgrade_does_not_wait_on_idle_mode_none_subscriber() {
    let d = Daemon::start();
    let mut setup = Client::connect(&d.socket, "setup").unwrap();
    setup.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let instance = setup.welcome.instance.clone().unwrap();
    create(&mut setup, "t", &["sleep", "100"], 80, 24);
    drop(setup);

    // 1. An idle `mode: none` subscriber that never reads after `SubscribeReply`.
    let mut idle_sub = Client::connect(&d.socket, "idle-mode-none").unwrap();
    idle_sub.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: SubscribeReply = idle_sub.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();

    // 2. A connection left completely idle after `WELCOME` (never reads or sends again).
    let mut idle_hello = Client::connect(&d.socket, "idle-hello-only").unwrap();
    idle_hello.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let t0 = Instant::now();
    let upg: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match asker.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart on upgrader, got {e}"),
        }
    }
    drop(asker);

    // Neither idle client is read or dropped; connect directly to the holder's shared listener
    // (blocks event-driven until generation 2 accepts and answers WELCOME).
    let after = Client::connect(&d.socket, "after-upgrade").unwrap();
    let elapsed = t0.elapsed();
    eprintln!("upgrade with idle mode-none subscriber: {elapsed:?}");
    assert_eq!(after.welcome.instance.as_deref(), Some(instance.as_str()));
    assert_eq!(after.welcome.generation, Some(2));
    assert!(
        elapsed < Duration::from_millis(900),
        "upgrade with idle mode-none subscriber took {elapsed:?} (expected < 900 ms)\n{}",
        d.log()
    );
    assert!(
        !d.log().contains("stopped draining"),
        "idle connections with free socket buffer must not trigger the stall backstop:\n{}",
        d.log()
    );

    // Even after the old brain exited and generation 2 is serving, both idle connections still
    // read their buffered `ERROR restart` cleanly.
    for (name, client) in [("idle_sub", &mut idle_sub), ("idle_hello", &mut idle_hello)] {
        loop {
            match client.next_frame() {
                Ok(_) => {}
                Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
                Err(e) => panic!("{name}: expected buffered ERROR restart, got {e}"),
            }
        }
    }
}

/// A client that stops reading with a full kernel socket buffer (detected event-driven via
/// `flow == "blocked"` on `status_follow`, no sleeps or `SIGSTOP`) hits the transport-only
/// no-progress stall backstop so the upgrade still finishes, and the daemon log identifies the
/// stalled connection by its `conn` id and sanitized `HELLO.client`.
#[test]
fn upgrade_completes_when_stuck_client_has_full_buffer_and_logs_client() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
        "--block-high",
        "65536",
        "--block-low",
        "16384",
    ]);
    let mut setup = Client::connect(&d.socket, "setup").unwrap();
    setup.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let instance = setup.welcome.instance.clone().unwrap();
    create(&mut setup, "flood", &["yes", "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"], 80, 24);
    drop(setup);

    let mut sf = follow_status(&d);

    // Connect with control/bidi characters in `HELLO.client` to verify log sanitization too.
    let mut stuck = Client::connect(&d.socket, "\u{202e}stuck-viewer\n1").unwrap();
    stuck.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let stuck_conn = stuck.welcome.conn.expect("stuck WELCOME.conn");
    let _: SubscribeReply = stuck.request(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();

    // Stop reading `stuck` and wait event-driven until its socket buffer is full and `ConnOut`
    // crosses `block_high` (`flow == "blocked"`).
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "flood" && t.flow == "blocked"));

    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let upg: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match asker.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart on upgrader, got {e}"),
        }
    }
    drop(asker);
    drop(sf);

    // Keep `stuck` open and unread; the no-progress stall backstop ends the old brain so
    // generation 2 serves without hanging forever.
    let mut after = Client::connect(&d.socket, "after-stuck-upgrade").unwrap();
    after.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    assert_eq!(after.welcome.instance.as_deref(), Some(instance.as_str()));
    assert_eq!(after.welcome.generation, Some(2));
    let list: ListReply = after.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "flood"), "flood terminal carried over");

    let log = d.log();
    let want = format!("upgrade: connection {stuck_conn} (stuck-viewer1) stopped draining");
    assert!(log.contains(&want), "expected stalled-connection log `{want}` in:\n{log}");
    assert!(!log.contains('\u{202e}'), "unsanitized bidi character leaked into log:\n{log}");
    assert!(!log.contains("(upgrader) stopped draining"), "healthy upgrader should not stall:\n{log}");
    drop(stuck);
}

/// A user `kill` (`reply: true`) accepted before an upgrade cut must NOT finish the terminal while
/// `self.cut` is active: only `kill_all` (`reply: false`, namespace shutdown) bypasses the cut.
/// If the killed program exits during the cut, the terminal stays cut until `Resume` (or handoff).
#[test]
fn user_kill_racing_upgrade_cut_waits_for_resume() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
        "--kill-term-after-ms",
        "10000",
        "--kill-grace",
        "15",
    ]);

    let hup_fifo = d.dir.join("hup-seen.fifo");
    let exit_fifo = d.dir.join("exit-now.fifo");
    let cut_entered = d.dir.join("cut-entered.fifo");
    let cut_release = d.dir.join("cut-release.fifo");
    for p in [&hup_fifo, &exit_fifo, &cut_entered, &cut_release] {
        assert!(std::process::Command::new("mkfifo").arg(p).status().unwrap().success());
    }
    let mut hup_fd = std::fs::OpenOptions::new().read(true).write(true).open(&hup_fifo).unwrap();
    let exit_fd = std::fs::OpenOptions::new().read(true).write(true).open(&exit_fifo).unwrap();
    let mut cut_entered_fd = std::fs::OpenOptions::new().read(true).write(true).open(&cut_entered).unwrap();
    let cut_release_fd = std::fs::OpenOptions::new().read(true).write(true).open(&cut_release).unwrap();

    struct FifoGuard {
        fd: std::fs::File,
        sent: bool,
    }
    impl FifoGuard {
        fn go(&mut self) {
            if !self.sent {
                self.sent = true;
                let _ = self.fd.write_all(b"go\n");
            }
        }
    }
    impl Drop for FifoGuard {
        fn drop(&mut self) {
            self.go();
        }
    }
    let mut exit_guard = FifoGuard { fd: exit_fd, sent: false };
    let mut release_guard = FifoGuard { fd: cut_release_fd, sent: false };

    let mut obs = Client::connect(&d.socket, "obs").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let script = format!(
        "got=0; trap 'trap \"\" HUP; got=1; kill $sp 2>/dev/null; printf h > \"{}\"' HUP; trap '' TERM; \
         sleep 60 & sp=$!; printf READY; while [ $got = 0 ]; do wait $sp 2>/dev/null; done; \
         line=; while [ \"$line\" != go ]; do read -r line < '{}' || true; done; exit 0",
        hup_fifo.display(),
        exit_fifo.display()
    );
    create(&mut obs, "t", &["sh", "-c", &script], 80, 24);
    let _so = subscribe(&mut obs, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut sf = follow_status(&d);
    // Connect `probe` before the upgrade starts (the brain stops accepting during the cut).
    let mut probe = Client::connect(&d.socket, "probe").unwrap();
    probe.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    // 1. User `kill` (`reply: true`) arrives before the cut; shell traps HUP and pauses on `exit_fifo`.
    let sock = d.socket.clone();
    let killer_thread = std::thread::spawn(move || {
        let mut killer = Client::connect(&sock, "killer").unwrap();
        killer.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        killer.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });
    let mut pfds = [rustix::event::PollFd::new(&hup_fd, rustix::event::PollFlags::IN)];
    let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
    assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "shell did not receive HUP");
    let mut b = [0u8; 1];
    hup_fd.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"h");

    // 2. Start a holder upgrade whose final check pauses on `cut_release` after `TermOp::Cut` finishes,
    //    then fails so `Resume` runs.
    let state = d.dir.join("trial-done");
    let wrapper = d.dir.join("cut-gate.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nprintf 'cut\\n' > '{}'\nline=\nwhile [ \"$line\" != go ]; do\n  read -r line < '{}' || true\ndone\nexit 1\n",
            state.display(),
            state.display(),
            bin(),
            cut_entered.display(),
            cut_release.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: UpgradeReply = asker
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();
    let mut pfds = [rustix::event::PollFd::new(&cut_entered_fd, rustix::event::PollFlags::IN)];
    assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "upgrade did not reach cut");
    let mut mark = [0u8; 4];
    cut_entered_fd.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"cut\n");

    // 3. Let the killed program exit while `self.cut == true`. Wait until the holder's `killed`
    //    report (queued on the hold link strictly behind `exited`) appears in status.
    exit_guard.go();
    wait_status(&mut sf, |st| st.daemon.closes.iter().any(|c| c.id == "t"));

    // 4. Probe `t` while still cut: `TermOp::Kill` queues behind `TermOp::Exited` on `t`'s owner
    //    thread. If `finish()` illegally ran during the cut, `t` is gone (`no_terminal`); with the
    //    fix, `t` stays cut and refuses with `busy` until `Resume`.
    let err = probe.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap_err();
    assert_eq!(
        err.code(),
        Some(code::BUSY),
        "user kill must not finish a terminal during upgrade cut: {err}\n{}",
        d.log()
    );
    let list: ListReply = probe.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "t"), "terminal t must stay in list until Resume");

    // 5. Release the failed upgrade (`Resume`): now `t` finishes cleanly and the original `killer` gets ok.
    release_guard.go();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }
    killer_thread.join().unwrap().expect("original user kill reply succeeds after Resume");
    read_until(&mut obs, &mut seen, 10, |s| s.closed);
}

/// A client that half-closes (`SHUT_WR`) right before an upgrade commit while its writer still has
/// frames queued in `ConnOut` must stay in the drain set until its writer finishes, rather than
/// having its remaining frames truncated by `exit(0)`.
#[test]
fn upgrade_drains_half_closed_leaving_connection_before_exit() {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    const BLOCK_HIGH: usize = 512 * 1024;
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
        "--block-high",
        "524288",
        "--block-low",
        "131072",
    ]);
    let mut setup = Client::connect(&d.socket, "setup").unwrap();
    setup.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let instance = setup.welcome.instance.clone().unwrap();
    create(&mut setup, "flood", &["yes", "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"], 80, 24);
    drop(setup);

    let mut sf = follow_status(&d);

    // Connect a raw UnixStream so we can half-close only its write side (`Shutdown::Write`).
    let mut leaving = UnixStream::connect(&d.socket).unwrap();
    leaving.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut dec = frame::FrameDecoder::default();
    let mut rbuf = [0u8; 64 * 1024];
    let mut read_one = |s: &mut UnixStream, dec: &mut frame::FrameDecoder| -> frame::Frame {
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(&mut rbuf).unwrap();
            assert!(n > 0, "unexpected EOF before subscribe reply");
            dec.feed(&rbuf[..n]);
        }
    };
    leaving
        .write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: PROTO, client: "leaving-halfclose".into() }))
        .unwrap();
    assert_eq!(read_one(&mut leaving, &mut dec).ty, ty::WELCOME);
    let sub = Request { req: 1, op: sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None) };
    leaving.write_all(&frame::encode_json(ty::REQUEST, 0, &sub)).unwrap();
    assert_eq!(read_one(&mut leaving, &mut dec).ty, ty::REPLY);

    // Stop reading `leaving` and wait event-driven until its kernel socket buffer is full and
    // `ConnOut` holds >= 512 KiB (`flow == "blocked"`).
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "flood" && t.flow == "blocked"));

    // Half-close `leaving`'s write half: `conn_task` leaves its read loop, detaches from `flood`,
    // calls `close_after_drain`, and stays in `writer.await` draining the >= 512 KiB queue.
    leaving.shutdown(Shutdown::Write).unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "flood" && t.subscribers.is_empty()));

    // Trigger an upgrade while `leaving` is past its read loop and still draining its writer.
    let mut asker = Client::connect(&d.socket, "upgrader").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let upg: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(upg.generation, 1);
    loop {
        match asker.next_frame() {
            Ok(_) => {}
            Err(g3d::ClientError::Wire(e)) if e.code == code::RESTART => break,
            Err(e) => panic!("expected ERROR restart on upgrader, got {e}"),
        }
    }
    drop(asker);
    drop(sf);

    // Drain `leaving` to EOF: every queued frame (>= 512 KiB in ConnOut + kernel buffer) must
    // arrive intact on frame boundaries (no mid-frame truncation, no appended `ERROR restart`).
    let mut total_bytes = 0usize;
    let mut saw_error = false;
    loop {
        while let Some(f) = dec.next_frame().unwrap() {
            if f.ty == ty::ERROR {
                saw_error = true;
            }
            total_bytes += frame::HEADER_LEN + f.payload.len();
        }
        let n = leaving.read(&mut rbuf).unwrap();
        if n == 0 {
            break;
        }
        dec.feed(&rbuf[..n]);
    }
    assert_eq!(dec.pending(), 0, "leaving connection truncated mid-frame ({} trailing bytes)", dec.pending());
    assert!(!saw_error, "half-closed leaving connection must not receive ERROR restart behind its drain");
    assert!(
        total_bytes >= BLOCK_HIGH,
        "leaving connection drained only {total_bytes} B (< {BLOCK_HIGH} B queued in ConnOut); exit(0) cut it off"
    );

    let after = Client::connect(&d.socket, "after-leaving-upgrade").unwrap();
    assert_eq!(after.welcome.instance.as_deref(), Some(instance.as_str()));
    assert_eq!(after.welcome.generation, Some(2));
    assert!(!d.log().contains("stopped draining"), "actively draining leaving conn must not stall:\n{}", d.log());
}

mod sigcount {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicI32, AtomicU8, AtomicUsize, Ordering};

    static HUP_COUNT: AtomicUsize = AtomicUsize::new(0);
    static TERM_COUNT: AtomicUsize = AtomicUsize::new(0);
    static EVENT_FD: AtomicI32 = AtomicI32::new(-1);
    static EXIT_FD: AtomicI32 = AtomicI32::new(-1);
    static DONE_WR_FD: AtomicI32 = AtomicI32::new(-1);
    static TERM_WR_FD: AtomicI32 = AtomicI32::new(-1);
    static SPIN_MODE: AtomicU8 = AtomicU8::new(b'T');
    static TAG: AtomicU8 = AtomicU8::new(b'P');

    extern "C" fn on_hup(_: libc::c_int) {
        HUP_COUNT.fetch_add(1, Ordering::SeqCst);
        let fd = EVENT_FD.load(Ordering::SeqCst);
        if fd >= 0 {
            let buf = [TAG.load(Ordering::SeqCst), b'H'];
            // SAFETY: 2-byte write (<= PIPE_BUF) to a pre-opened O_RDWR FIFO is atomic and async-signal-safe.
            unsafe { libc::write(fd, buf.as_ptr().cast(), 2) };
        }
    }

    extern "C" fn on_term(_: libc::c_int) {
        TERM_COUNT.fetch_add(1, Ordering::SeqCst);
        let fd = EVENT_FD.load(Ordering::SeqCst);
        if fd >= 0 {
            let buf = [TAG.load(Ordering::SeqCst), b'T'];
            // SAFETY: 2-byte write (<= PIPE_BUF) to a pre-opened O_RDWR FIFO is atomic and async-signal-safe.
            unsafe { libc::write(fd, buf.as_ptr().cast(), 2) };
        }
        let tw = TERM_WR_FD.load(Ordering::SeqCst);
        if tw >= 0 {
            let b = [1u8];
            // SAFETY: 1-byte async-signal-safe wake to internal self-pipe.
            unsafe { libc::write(tw, b.as_ptr().cast(), 1) };
        }
    }

    /// Runs on libtest's main thread (Thread 0) while the test worker thread masks HUP/TERM/USR1,
    /// keeping the signal-receiving thread actively executing syscalls on CPU so back-to-back
    /// `kill(pid)` + `kill(-fg)` cannot coalesce on a sleeping thread. Uses only async-signal-safe
    /// calls (`read`, `write`, atomics).
    extern "C" fn on_usr1_spin(_: libc::c_int) {
        let efd = EVENT_FD.load(Ordering::SeqCst);
        let xfd = EXIT_FD.load(Ordering::SeqCst);
        let dfd = DONE_WR_FD.load(Ordering::SeqCst);
        let mode = SPIN_MODE.load(Ordering::SeqCst);
        let ready = [TAG.load(Ordering::SeqCst), b'R'];
        // SAFETY: 2-byte atomic write to pre-opened FIFO.
        unsafe { libc::write(efd, ready.as_ptr().cast(), 2) };
        let mut exited_early = 0u8;
        loop {
            if mode == b'T' && TERM_COUNT.load(Ordering::SeqCst) > 0 {
                break;
            }
            let mut b = [0u8; 1];
            // SAFETY: non-blocking 1-byte read from pre-opened exit FIFO.
            let n = unsafe { libc::read(xfd, b.as_mut_ptr().cast(), 1) };
            if n == 1 {
                exited_early = 1;
                break;
            }
            std::hint::spin_loop();
        }
        let done = [TAG.load(Ordering::SeqCst), b'D'];
        // SAFETY: 2-byte atomic write to pre-opened FIFO announcing spin loop completion.
        unsafe { libc::write(efd, done.as_ptr().cast(), 2) };
        // SAFETY: 1-byte wake to worker thread on internal self-pipe.
        unsafe { libc::write(dfd, (&raw const exited_early).cast(), 1) };
    }

    fn install_handler(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
        // SAFETY: installing a plain async-signal-safe handler with zeroed sa_flags and empty mask.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handler as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            assert_eq!(libc::sigaction(sig, &sa, std::ptr::null_mut()), 0, "sigaction({sig})");
        }
    }

    fn block_on_current_thread(sigs: &[libc::c_int]) {
        // SAFETY: blocking signals on the current thread only via pthread_sigmask.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for &s in sigs {
                libc::sigaddset(&mut set, s);
            }
            assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()), 0);
        }
    }

    fn write_all_raw(fd: i32, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            // SAFETY: writing from a valid slice to an open fd.
            let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
            if n > 0 {
                data = &data[n as usize..];
            } else if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            } else {
                return false;
            }
        }
        true
    }

    fn poll_until_readable(fd: i32, term_rd: Option<i32>) -> bool {
        loop {
            if term_rd.is_some() && TERM_COUNT.load(Ordering::SeqCst) > 0 {
                return false;
            }
            let mut pfds = [
                libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: term_rd.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
            ];
            let nfds = if term_rd.is_some() { 2 } else { 1 };
            // SAFETY: valid pollfd array of length nfds on open fds.
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, -1) };
            if r < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll(exit_fd): {}", std::io::Error::last_os_error());
            }
            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                return true;
            }
            if term_rd.is_some() && (pfds[1].revents & libc::POLLIN) != 0 {
                return false;
            }
        }
    }

    fn wait_exit_byte(exit_fd: i32) {
        loop {
            let mut b = [0u8; 1];
            // SAFETY: reading one byte from an open non-blocking/blocking FIFO.
            let n = unsafe { libc::read(exit_fd, b.as_mut_ptr().cast(), 1) };
            if n == 1 || n == 0 {
                return;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == std::io::ErrorKind::WouldBlock {
                poll_until_readable(exit_fd, None);
                continue;
            }
            panic!("read(exit_fd): {err}");
        }
    }

    pub fn run_helper() {
        let Ok(role) = std::env::var("TEST_SIGCOUNT_ROLE") else { return };
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;

        let tag = std::env::var("TEST_SIGCOUNT_TAG").unwrap_or_else(|_| "P".into()).as_bytes()[0];
        let event_path = std::env::var("TEST_SIGCOUNT_EVENT_FIFO").unwrap();
        let exit_path = std::env::var("TEST_SIGCOUNT_EXIT_FIFO").unwrap();
        let result_path = std::env::var("TEST_SIGCOUNT_RESULT").unwrap();
        let spin = std::env::var("TEST_SIGCOUNT_SPIN").unwrap_or_else(|_| "T".into());
        let post_hup_print = std::env::var("TEST_SIGCOUNT_POST_HUP_PRINT").ok();
        let post_flood_bytes: usize =
            std::env::var("TEST_SIGCOUNT_POST_SIG_FLOOD_BYTES").ok().and_then(|s| s.parse().ok()).unwrap_or(0);

        let mut child = if role == "fg_pair" || role == "fg_and_bg" {
            let child_tag = if role == "fg_pair" { "C" } else { "B" };
            let child_exit = std::env::var("TEST_SIGCOUNT_CHILD_EXIT_FIFO").unwrap();
            let child_result = std::env::var("TEST_SIGCOUNT_CHILD_RESULT").unwrap();
            let exe = std::env::current_exe().unwrap();
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["--exact", "signal_count_helper", "--nocapture", "--test-threads=1"])
                .env("TEST_SIGCOUNT_ROLE", "leaf")
                .env("TEST_SIGCOUNT_TAG", child_tag)
                .env("TEST_SIGCOUNT_EVENT_FIFO", &event_path)
                .env("TEST_SIGCOUNT_EXIT_FIFO", &child_exit)
                .env("TEST_SIGCOUNT_RESULT", &child_result)
                .env("TEST_SIGCOUNT_SPIN", &spin)
                .env_remove("TEST_SIGCOUNT_POST_HUP_PRINT")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if role == "fg_and_bg" {
                // SAFETY: setpgid(0, 0) between fork and exec puts child in its own background pgrp.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setpgid(0, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            Some(cmd.spawn().expect("spawn signal_count_helper child"))
        } else {
            None
        };

        let event_file = std::fs::OpenOptions::new().write(true).open(&event_path).unwrap();
        let exit_file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&exit_path).unwrap();
        let efd = event_file.as_raw_fd();
        let xfd = exit_file.as_raw_fd();

        TAG.store(tag, Ordering::SeqCst);
        EVENT_FD.store(efd, Ordering::SeqCst);
        EXIT_FD.store(xfd, Ordering::SeqCst);

        let mut term_pipe = [-1i32; 2];
        // SAFETY: creating an internal self-pipe for SIGTERM wakeups in non-spinning mode.
        assert_eq!(unsafe { libc::pipe(term_pipe.as_mut_ptr()) }, 0, "pipe(term)");
        TERM_WR_FD.store(term_pipe[1], Ordering::SeqCst);

        install_handler(libc::SIGHUP, on_hup);
        install_handler(libc::SIGTERM, on_term);

        let mut write_ok = true;
        match spin.as_str() {
            "T" | "X" => {
                let mode = spin.as_bytes()[0];
                SPIN_MODE.store(mode, Ordering::SeqCst);
                let mut done_pipe = [-1i32; 2];
                // SAFETY: creating an internal self-pipe for spin-completion wakeup.
                assert_eq!(unsafe { libc::pipe(done_pipe.as_mut_ptr()) }, 0, "pipe(done)");
                DONE_WR_FD.store(done_pipe[1], Ordering::SeqCst);
                let exited_early = if std::thread::current().name() == Some("main") {
                    on_usr1_spin(libc::SIGUSR1);
                    let mut flag = [0u8; 1];
                    // SAFETY: reading the 1-byte completion flag written by on_usr1_spin.
                    assert_eq!(unsafe { libc::read(done_pipe[0], flag.as_mut_ptr().cast(), 1) }, 1);
                    flag[0] != 0
                } else {
                    install_handler(libc::SIGUSR1, on_usr1_spin);
                    // Mask HUP/TERM/USR1 on libtest's worker thread so all three route exclusively
                    // to Thread 0, which spins actively in `on_usr1_spin`.
                    block_on_current_thread(&[libc::SIGHUP, libc::SIGTERM, libc::SIGUSR1]);
                    // SAFETY: delivering SIGUSR1 to self (routes to Thread 0, the only unmasked thread).
                    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGUSR1) }, 0, "kill(self, SIGUSR1)");
                    let mut flag = [0u8; 1];
                    loop {
                        // SAFETY: blocking 1-byte read from internal done pipe.
                        let n = unsafe { libc::read(done_pipe[0], flag.as_mut_ptr().cast(), 1) };
                        if n == 1 {
                            break flag[0] != 0;
                        }
                        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        panic!("read(done_pipe): {}", std::io::Error::last_os_error());
                    }
                };
                // SAFETY: closing internal done pipe descriptors.
                unsafe {
                    libc::close(done_pipe[0]);
                    libc::close(done_pipe[1]);
                }
                if mode == b'T' && !exited_early {
                    wait_exit_byte(xfd);
                }
            }
            "N" => {
                assert!(write_all_raw(efd, &[tag, b'R']), "write ready event");
                if let Some(msg) = &post_hup_print {
                    if !poll_until_readable(xfd, Some(term_pipe[0])) {
                        write_ok = write_all_raw(1, msg.as_bytes());
                        let kind = if write_ok { b'P' } else { b'E' };
                        assert!(write_all_raw(efd, &[tag, kind]), "write printed event");
                        wait_exit_byte(xfd);
                    }
                } else {
                    wait_exit_byte(xfd);
                    if post_flood_bytes > 0 {
                        let chunk = [b'A'; 4096];
                        let mut left = post_flood_bytes;
                        while left > 0 {
                            let n = left.min(chunk.len());
                            if !write_all_raw(1, &chunk[..n]) {
                                write_ok = false;
                                break;
                            }
                            left -= n;
                        }
                    }
                }
            }
            other => panic!("unknown TEST_SIGCOUNT_SPIN={other:?}"),
        }
        TERM_WR_FD.store(-1, Ordering::SeqCst);
        // SAFETY: closing internal term self-pipe descriptors.
        unsafe {
            libc::close(term_pipe[0]);
            libc::close(term_pipe[1]);
        }

        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: non-blocking poll(0) of stdin (PTY slave for session leader).
        let pr = unsafe { libc::poll(&mut pfd, 1, 0) };
        let pty_hup = pr > 0 && (pfd.revents & libc::POLLHUP) != 0;

        // SAFETY: plain pid/pgrp/sid queries on self.
        let (pid, pgid, sid) = unsafe { (libc::getpid(), libc::getpgrp(), libc::getsid(0)) };
        let hup = HUP_COUNT.load(Ordering::SeqCst);
        let term = TERM_COUNT.load(Ordering::SeqCst);
        std::fs::write(
            &result_path,
            format!(
                "pid={pid} pgid={pgid} sid={sid} hup={hup} term={term} pty_hup={} write_ok={}\n",
                u8::from(pty_hup),
                u8::from(write_ok)
            ),
        )
        .unwrap();

        if let Some(mut c) = child.take() {
            loop {
                match c.wait() {
                    Ok(_) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("wait child: {e}"),
                }
            }
        }
    }

    pub struct ExitGuard {
        fds: Vec<std::fs::File>,
        sent: bool,
    }

    impl ExitGuard {
        pub fn new(fds: Vec<std::fs::File>) -> Self {
            Self { fds, sent: false }
        }

        pub fn release(&mut self) {
            if !self.sent {
                self.sent = true;
                for f in &mut self.fds {
                    let _ = f.write_all(b"X");
                }
            }
        }
    }

    impl Drop for ExitGuard {
        fn drop(&mut self) {
            self.release();
        }
    }

    pub fn mkfifo_rw(path: &Path) -> std::fs::File {
        assert!(std::process::Command::new("mkfifo").arg(path).status().unwrap().success());
        std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap()
    }

    pub fn read_event(fd: &mut std::fs::File) -> [u8; 2] {
        let mut pfds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
        let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
        loop {
            match rustix::event::poll(&mut pfds, Some(&ts)) {
                Ok(n) => {
                    assert_eq!(n, 1, "timed out waiting for helper signal event");
                    break;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => panic!("poll event_fifo: {e}"),
            }
        }
        let mut buf = [0u8; 2];
        fd.read_exact(&mut buf).unwrap();
        buf
    }

    pub fn helper_argv() -> Vec<String> {
        vec![
            std::env::current_exe().unwrap().to_str().unwrap().to_owned(),
            "--exact".into(),
            "signal_count_helper".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ]
    }

    pub fn parse_result(path: &Path) -> BTreeMap<String, i64> {
        let text = std::fs::read_to_string(path).unwrap();
        text.split_whitespace()
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap();
                (k.to_owned(), v.parse::<i64>().unwrap())
            })
            .collect()
    }
}

#[test]
fn signal_count_helper() {
    sigcount::run_helper();
}

#[test]
fn kill_hup_delivers_once_to_single_fg_process() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "0", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "leaf"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "T"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });

    loop {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"PT" => {}
            b"PD" => break,
            other => panic!("unexpected event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    killer.join().unwrap().unwrap();

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY should still be open: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM from escalation: {res:?}");
}

#[test]
fn kill_hup_delivers_once_to_each_member_of_two_process_fg_group() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "0", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let p_exit_path = d.dir.join("p-exit.fifo");
    let c_exit_path = d.dir.join("c-exit.fifo");
    let p_res_path = d.dir.join("p.res");
    let c_res_path = d.dir.join("c.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    // Release child before parent so parent waits for child and session leader exit can't SIGHUP child.
    let mut exit_guard =
        sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&c_exit_path), sigcount::mkfifo_rw(&p_exit_path)]);

    let mut c = d.client();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "fg_pair"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", p_exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", p_res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_CHILD_EXIT_FIFO", c_exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_CHILD_RESULT", c_res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "T"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();

    let (mut p_ready, mut c_ready) = (false, false);
    while !(p_ready && c_ready) {
        match &sigcount::read_event(&mut ev_fd) {
            b"PR" => p_ready = true,
            b"CR" => c_ready = true,
            other => panic!("unexpected ready event {:?}", std::str::from_utf8(other)),
        }
    }

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });

    let (mut p_done, mut c_done) = (false, false);
    while !(p_done && c_done) {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"CH" | b"PT" | b"CT" => {}
            b"PD" => p_done = true,
            b"CD" => c_done = true,
            other => panic!("unexpected signal event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    killer.join().unwrap().unwrap();

    let p = sigcount::parse_result(&p_res_path);
    let ch = sigcount::parse_result(&c_res_path);
    assert_eq!(ch["pgid"], p["pgid"], "child must share foreground pgrp: p={p:?} c={ch:?}");
    assert_eq!(p["pty_hup"], 0, "PTY should still be open: {p:?}");
    assert_eq!(p["hup"], 1, "parent in 2-proc fg must get exactly 1 HUP: p={p:?} c={ch:?}");
    assert_eq!(ch["hup"], 1, "child in 2-proc fg must get exactly 1 HUP: p={p:?} c={ch:?}");
    assert_eq!(p["term"], 1, "parent must get 1 TERM from escalation: p={p:?} c={ch:?}");
    assert_eq!(ch["term"], 1, "child must get 1 TERM from escalation: p={p:?} c={ch:?}");
}

#[test]
fn kill_hup_reaches_background_pgrp_once_alongside_fg() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "0", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let p_exit_path = d.dir.join("p-exit.fifo");
    let b_exit_path = d.dir.join("b-exit.fifo");
    let p_res_path = d.dir.join("p.res");
    let b_res_path = d.dir.join("b.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard =
        sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&b_exit_path), sigcount::mkfifo_rw(&p_exit_path)]);

    let mut c = d.client();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "fg_and_bg"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", p_exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", p_res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_CHILD_EXIT_FIFO", b_exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_CHILD_RESULT", b_res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "T"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();

    let (mut p_ready, mut b_ready) = (false, false);
    while !(p_ready && b_ready) {
        match &sigcount::read_event(&mut ev_fd) {
            b"PR" => p_ready = true,
            b"BR" => b_ready = true,
            other => panic!("unexpected ready event {:?}", std::str::from_utf8(other)),
        }
    }

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });

    let (mut p_done, mut b_done) = (false, false);
    while !(p_done && b_done) {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"BH" | b"PT" | b"BT" => {}
            b"PD" => p_done = true,
            b"BD" => b_done = true,
            other => panic!("unexpected signal event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    killer.join().unwrap().unwrap();

    let p = sigcount::parse_result(&p_res_path);
    let b = sigcount::parse_result(&b_res_path);
    assert_ne!(b["pgid"], p["pgid"], "background child must be in another pgrp: p={p:?} b={b:?}");
    assert_eq!(b["sid"], p["sid"], "background child must share session: p={p:?} b={b:?}");
    assert_eq!(p["pty_hup"], 0, "PTY should still be open: {p:?}");
    assert_eq!(p["hup"], 1, "fg process must get exactly 1 HUP: p={p:?} b={b:?}");
    assert_eq!(b["hup"], 1, "background pgrp process must get exactly 1 HUP: p={p:?} b={b:?}");
    assert_eq!(p["term"], 1, "fg process must get 1 TERM from escalation: p={p:?} b={b:?}");
    assert_eq!(b["term"], 1, "background process must get 1 TERM from escalation: p={p:?} b={b:?}");
}

#[test]
fn kill_term_delivers_once_and_records_single_term_step() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--kill-term-after-ms",
        "0",
        "--kill-grace",
        "10",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut sf = follow_status(&d);
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "leaf"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "X"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("TERM".into()) }))
    });

    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PT");
    // Two holder round-trips ensure `read_peer` has returned to `Holder::run()` and `self.tick()`
    // -> `advance_closings()` has run after `start_closing` before we let the program exit.
    create(&mut c, "sync1", &["true"], 40, 5);
    create(&mut c, "sync2", &["true"], 40, 5);
    exit_guard.release();
    killer.join().unwrap().unwrap();

    let st = wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));
    let close = st.daemon.closes.iter().find(|cl| cl.id == "t").unwrap();
    let signals: Vec<&str> = close.steps.iter().map(|s| s.signal.as_str()).collect();
    let res = sigcount::parse_result(&res_path);
    assert_eq!(signals, vec!["TERM"], "daemon.closes must record one TERM step: {close:?}");
    assert_eq!(res["term"], 1, "expected exactly 1 SIGTERM: {res:?}");
}

#[test]
fn kill_hup_captures_output_printed_after_hup() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "250", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut obs = d.client();
    obs.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut cap_client = d.client();
    cap_client.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let marker = "POST_HUP_SHUTDOWN_LINE";
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "leaf"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "N"),
        ("TEST_SIGCOUNT_POST_HUP_PRINT", &format!("{marker}\r\n")),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = obs
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    let _sub = subscribe(&mut obs, "t", Role::Watch, None);
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });

    loop {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"PT" => {}
            b"PP" => break,
            b"PE" => panic!("write to PTY after HUP failed (PTY master closed before program exited)"),
            other => panic!("unexpected event {:?}", std::str::from_utf8(other)),
        }
    }

    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.output, marker.as_bytes()));

    let cap: CaptureReply = cap_client
        .request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: Some(100), unwrap: Some(true) }))
        .unwrap();
    assert!(cap.text.contains(marker), "capture must hold post-HUP output; got: {:?}", cap.text);

    exit_guard.release();
    killer.join().unwrap().unwrap();
    read_until(&mut obs, &mut seen, 10, |s| s.closed);

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["write_ok"], 1, "post-HUP stdout write must succeed: {res:?}");
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open while program runs: {res:?}");
    assert_eq!(res["hup"], 1, "must receive exactly 1 HUP with no kernel master-close HUP: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM at 250 ms escalation: {res:?}");
}

#[test]
fn kill_term_delivers_no_hup_while_program_runs() {
    use std::collections::BTreeMap;

    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "250", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "leaf"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", "N"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(sigcount::helper_argv()),
            env: Some(env),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    // Second terminal ignores HUP and ends on the daemon's 250 ms TERM escalation, providing an
    // event-driven barrier past the old 100 ms master-close timer without any sleep in the test.
    create(&mut c, "gate", &["sh", "-c", "trap '' HUP; printf GATE_READY; exec sleep 60"], 40, 5);
    let mut gate_obs = d.client();
    gate_obs.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _gs = subscribe(&mut gate_obs, "gate", Role::Watch, None);
    let mut gate_seen = Seen::default();
    read_until(&mut gate_obs, &mut gate_seen, 10, |s| contains(&s.bytes, b"GATE_READY"));

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("TERM".into()) }))
    });

    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PT");

    // Kill `gate` with HUP: it exits when `--kill-term-after-ms 250` delivers SIGTERM.
    let _: Empty = c.request(Op::Kill(Kill { id: "gate".into(), signal: Some("HUP".into()) })).unwrap();

    exit_guard.release();
    killer.join().unwrap().unwrap();

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open while program runs: {res:?}");
    assert_eq!(res["hup"], 0, "kill --signal TERM must deliver zero SIGHUPs: {res:?}");
    assert_eq!(res["term"], 1, "kill --signal TERM must deliver exactly 1 SIGTERM: {res:?}");
}

/// Event-driven FIFO gate for `G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE` /
/// `G3D_TERMD_TEST_CANDIDATE_HOLD_FILE`: pauses an upgrade candidate after `terms_done` validation
/// (`Stage::Validating`), then releases it with `'g'` (proceed to `ready`) or `'a'` (`upgrade_abort`).
struct CandidateGate {
    entered: std::fs::File,
    hold: std::fs::File,
    released: bool,
}

impl CandidateGate {
    fn new(dir: &std::path::Path) -> Self {
        let entered = sigcount::mkfifo_rw(&dir.join("cand-entered.fifo"));
        let hold = sigcount::mkfifo_rw(&dir.join("cand-hold.fifo"));
        Self { entered, hold, released: false }
    }

    fn wait_validating(&mut self) {
        use std::io::Read;
        let mut pfds = [rustix::event::PollFd::new(&self.entered, rustix::event::PollFlags::IN)];
        let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
        loop {
            match rustix::event::poll(&mut pfds, Some(&ts)) {
                Ok(n) => {
                    assert_eq!(n, 1, "timed out waiting for candidate validation");
                    break;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => panic!("poll cand-entered.fifo: {e}"),
            }
        }
        let mut mark = [0u8; 11];
        self.entered.read_exact(&mut mark).unwrap();
        assert_eq!(&mark, b"validating\n");
    }

    fn abort(&mut self) {
        use std::io::Write;
        if !self.released {
            self.released = true;
            let _ = self.hold.write_all(b"a");
        }
    }
}

impl Drop for CandidateGate {
    fn drop(&mut self) {
        self.abort();
    }
}

fn spawn_sigcount_leaf_extra(
    c: &mut Client,
    id: &str,
    event_path: &std::path::Path,
    exit_path: &std::path::Path,
    res_path: &std::path::Path,
    spin: &str,
    extra: &[(&str, &str)],
) -> CreateReply {
    use std::collections::BTreeMap;
    let mut env: BTreeMap<String, Option<String>> = [
        ("TEST_SIGCOUNT_ROLE", "leaf"),
        ("TEST_SIGCOUNT_TAG", "P"),
        ("TEST_SIGCOUNT_EVENT_FIFO", event_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_EXIT_FIFO", exit_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_RESULT", res_path.to_str().unwrap()),
        ("TEST_SIGCOUNT_SPIN", spin),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), Some(v.into())))
    .collect();
    for &(k, v) in extra {
        env.insert(k.into(), Some(v.into()));
    }
    c.request(Op::Create(Create {
        id: id.into(),
        argv: Some(sigcount::helper_argv()),
        env: Some(env),
        cols: 80,
        rows: 24,
        ..Default::default()
    }))
    .unwrap()
}

fn spawn_sigcount_leaf(
    c: &mut Client,
    id: &str,
    event_path: &std::path::Path,
    exit_path: &std::path::Path,
    res_path: &std::path::Path,
    spin: &str,
) -> CreateReply {
    spawn_sigcount_leaf_extra(c, id, event_path, exit_path, res_path, spin, &[])
}

/// On namespace end (`Holder::end`), the holder keeps its PTY master dup open until the program is
/// reaped, so closing the brain does not inject a kernel hangup `SIGHUP` on top of the close rule.
#[test]
fn namespace_end_delivers_one_hup_with_no_kernel_hangup() {
    let mut d = Daemon::start_env(
        &["--idle-exit", "0", "--kill-term-after-ms", "0", "--kill-grace", "10"],
        &[("G3D_TERMD_TEST_BRAIN_HANG_FILE", "brain-hang")],
    );
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    let brain_pid = c.welcome.pid.unwrap();
    spawn_sigcount_leaf(&mut c, "t", &event_path, &exit_path, &res_path, "T");
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    // Park any replacement brain before `hello`, SIGKILL the current brain, wait for socket EOF,
    // then SIGTERM the holder so `Holder::end` runs directly with no brain holding the master fd.
    std::fs::write(d.dir.join("brain-hang"), b"").unwrap();
    unsafe { libc::kill(brain_pid as i32, libc::SIGKILL) };
    assert!(c.next_frame().is_err(), "expected EOF after brain SIGKILL");
    unsafe { libc::kill(d.pid() as i32, libc::SIGTERM) };

    loop {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"PT" => {}
            b"PD" => break,
            other => panic!("unexpected event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    let st = d.child.take().unwrap().wait().unwrap();
    assert!(st.success(), "holder exited with {st}\n{}", d.log());

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open until reap on namespace end: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP on namespace end: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM from escalation: {res:?}");
}

/// If the brain crashes mid-kill, the holder still holds its PTY master dup until the program is
/// reaped (no kernel `SIGHUP` on brain exit), does not revive the killed terminal on the next
/// brain, and closes the master and frees the slot on reap.
#[test]
fn brain_crash_mid_kill_delivers_no_kernel_hup() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--kill-term-after-ms",
        "0",
        "--kill-grace",
        "10",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain_pid = c.welcome.pid.unwrap();
    spawn_sigcount_leaf(&mut c, "t", &event_path, &exit_path, &res_path, "N");
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("TERM".into()) }))
    });
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PT");

    // SIGKILL the brain while `t` is still mid-kill and reconnect to gen 2.
    unsafe { libc::kill(brain_pid as i32, libc::SIGKILL) };
    let mut c2 = d.reconnect(&instance);
    assert_eq!(c2.welcome.generation, Some(2));
    let list: ListReply = c2.request(Op::List).unwrap();
    assert!(!list.terminals.iter().any(|t| t.id == "t"), "killed terminal must not revive on new brain: {list:?}");

    let mut sf = follow_status(&d);
    exit_guard.release();
    wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));
    let _ = killer.join().unwrap();

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open across brain crash mid-kill: {res:?}");
    assert_eq!(res["hup"], 0, "brain crash mid-kill(TERM) must not inject kernel SIGHUP: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM: {res:?}");

    // Confirm the slot and id are freed on reap.
    create(&mut c2, "t", &["sleep", "100"], 80, 24);
}

/// If a brain upgrade completes mid-kill, the old brain's exit must not close the last PTY master
/// fd (the holder keeps its dup until reap), the candidate must not revive the killed terminal,
/// and the program must receive zero kernel `SIGHUP`s.
#[test]
fn completed_upgrade_mid_kill_delivers_no_kernel_hup() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--kill-term-after-ms",
        "0",
        "--kill-grace",
        "10",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "keep", &["sleep", "100"], 80, 24);
    spawn_sigcount_leaf(&mut c, "t", &event_path, &exit_path, &res_path, "N");
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("TERM".into()) }))
    });
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PT");

    // Complete a brain upgrade while `t` is still alive mid-kill.
    let r: UpgradeReply = c.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(r.generation, 1);
    assert_eq!(c.next_frame().unwrap_err().code(), Some(code::RESTART));
    let mut c2 = d.reconnect(&instance);
    assert_eq!(c2.welcome.generation, Some(2));
    let list: ListReply = c2.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "keep"), "live terminal kept across upgrade: {list:?}");
    assert!(!list.terminals.iter().any(|t| t.id == "t"), "killed terminal must not carry into new brain: {list:?}");

    let mut sf = follow_status(&d);
    exit_guard.release();
    wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));
    let _ = killer.join().unwrap();

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open across completed upgrade mid-kill: {res:?}");
    assert_eq!(res["hup"], 0, "completed upgrade mid-kill(TERM) must not inject kernel SIGHUP: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM: {res:?}");

    // Confirm the slot and id are freed on reap.
    create(&mut c2, "t", &["sleep", "100"], 80, 24);
}

/// On an owner-thread panic (`Owner::abandon`), both holder and brain keep the PTY master open
/// until the program is reaped so the program receives only one `SIGHUP` (no kernel hangup).
#[test]
fn owner_abandon_delivers_one_hup_with_no_kernel_hangup() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "0", "--kill-grace", "10"]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    spawn_sigcount_leaf(&mut c, "t", &event_path, &exit_path, &res_path, "T");
    let sub = subscribe(&mut c, "t", Role::Own, None);
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    c.input(sub.handle, b"\x00g3d-termd-test-panic\x00").unwrap();
    loop {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"PT" => {}
            b"PD" => break,
            other => panic!("unexpected event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    assert!(
        seen.events.iter().any(|e| matches!(e, Event::Error { code, .. } if code == code::PANIC)),
        "expected panic error event: {:?}",
        seen.events
    );

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open until reap on Owner::abandon: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP on Owner::abandon: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM from escalation: {res:?}");
}

/// When a brain `release` arrives at the holder while the killed program has not yet been reaped
/// (`t.exit.is_none()`), the holder marks `t.released` (allowing id reuse) while keeping its PTY
/// master dup open until reap so closing the brain's master does not add a kernel `SIGHUP`.
#[test]
fn release_before_exit_keeps_holder_master_until_reap() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--kill-term-after-ms",
            "0",
            "--kill-grace",
            "10",
            "--status-min-interval-ms",
            "20",
            "--status-interval-ms",
            "20",
        ],
        &[("G3D_TERMD_TEST_ABANDON_NO_WAIT_FILE", "abandon-now")],
    );
    std::fs::write(d.dir.join("abandon-now"), b"").unwrap();
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    spawn_sigcount_leaf(&mut c, "t", &event_path, &exit_path, &res_path, "T");
    let sub = subscribe(&mut c, "t", Role::Own, None);
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    // Start status_follow while `t` is live so we can wait for a status snapshot without `t`
    // before reusing id `"t"`.
    let mut sf = follow_status(&d);
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t"));

    // Abandon without waiting: brain drops its master and sends `release` while `t` is still alive.
    c.input(sub.handle, b"\x00g3d-termd-test-panic\x00").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    wait_status(&mut sf, |st| !st.terminals.iter().any(|t| t.id == "t"));

    // Reusing id `"t"` succeeds immediately, proving the holder already processed `release` while
    // the old process is still running.
    let mut c2 = d.client();
    create(&mut c2, "t", &["sleep", "100"], 80, 24);

    loop {
        match &sigcount::read_event(&mut ev_fd) {
            b"PH" | b"PT" => {}
            b"PD" => break,
            other => panic!("unexpected event {:?}", std::str::from_utf8(other)),
        }
    }
    exit_guard.release();
    wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["pty_hup"], 0, "holder must keep master open after release until reap: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP across release-before-exit: {res:?}");
    assert_eq!(res["term"], 1, "expected 1 SIGTERM from escalation: {res:?}");
}

/// The owner's killing backstop (`kill_grace + 3 s`) is guarded by `!self.cut || self.leaving_kill`:
/// an upgrade cut that lasts past `kill_grace + 3 s` must not finish a mid-kill terminal inside
/// the cut, and `Resume` must finish it with its real exit status rather than backstop `None`.
#[test]
fn killing_backstop_waits_for_upgrade_cut_to_resume() {
    use std::io::Read;

    // `--kill-grace 3` leaves ample headroom for candidate fork/exec/hello/cut under load and puts
    // the backstop at 6 000 ms; waiting for daemon-stamped `doc.at` at least 6 600 ms past
    // `close.at` (driven by 3 300 ms status keepalives, zero sleeps) proves the backstop deadline
    // and a full 500 ms owner poll cycle elapsed inside the cut.
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--kill-term-after-ms",
            "10000",
            "--kill-grace",
            "3",
            "--upgrade-deadline",
            "20",
            "--status-min-interval-ms",
            "250",
            "--status-interval-ms",
            "250",
            "--status-keepalive-ms",
            "3300",
        ],
        &[
            ("G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE", "cand-entered.fifo"),
            ("G3D_TERMD_TEST_CANDIDATE_HOLD_FILE", "cand-hold.fifo"),
        ],
    );
    let mut cand_gate = CandidateGate::new(&d.dir);
    let hup_path = d.dir.join("hup.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let mut hup_fd = sigcount::mkfifo_rw(&hup_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut obs = d.client();
    let script = format!(
        "got=0; trap 'trap \"\" HUP; got=1; kill $sp 2>/dev/null; printf h > \"{}\"' HUP; trap '' TERM; \
         sleep 60 & sp=$!; printf READY; while [ $got = 0 ]; do wait $sp 2>/dev/null; done; \
         dd bs=1 count=1 < '{}' >/dev/null 2>&1; exit 42",
        hup_path.display(),
        exit_path.display()
    );
    create(&mut obs, "t", &["sh", "-c", &script], 80, 24);
    let _so = subscribe(&mut obs, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut obs, &mut seen, 10, |s| contains(&s.bytes, b"READY"));

    let mut probe = d.client();
    let mut asker = d.client();
    let mut sf = d.client();
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(250) })).unwrap();

    // 1. Start user kill (`HUP`) and wait for the shell to catch it.
    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });
    let mut hb = [0u8; 1];
    hup_fd.read_exact(&mut hb).unwrap();
    assert_eq!(&hb, b"h");

    // 2. Start a brain upgrade and pause the candidate in `Stage::Validating` (`self.cut == true`).
    let _: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    cand_gate.wait_validating();

    // 3. Let `t` exit with code 42 while cut and learn `close.at` from status.
    exit_guard.release();
    let closed_doc = wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));
    let close_at = closed_doc.daemon.closes.iter().find(|cl| cl.id == "t").unwrap().at;

    // 4. Advance past `kill_grace + 3 s` (6 000 ms) + one 500 ms poll cycle via daemon keepalives.
    let past = wait_status(&mut sf, |st| st.at.saturating_sub(close_at) >= 6600);
    assert!(
        past.at.saturating_sub(close_at) >= 6600,
        "keepalive stamp {} ms did not clear backstop past close_at {}",
        past.at,
        close_at
    );

    // 5. While still cut, `t` must remain cut (`BUSY`, still in `List`) with no backstop log.
    let err = probe.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap_err();
    assert_eq!(err.code(), Some(code::BUSY), "backstop must not finish mid-kill terminal inside cut: {err}");
    let list: ListReply = probe.request(Op::List).unwrap();
    assert!(list.terminals.iter().any(|t| t.id == "t"), "terminal t must stay in list until Resume");
    assert!(!d.log().contains("the holder never reported"), "backstop fired inside cut:\n{}", d.log());

    // 6. Abort upgrade (`Resume`): `t` finishes with real exit status (code 42 or KILL, never None).
    cand_gate.abort();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }
    killer.join().unwrap().expect("original kill reply succeeds after Resume");
    read_until(&mut obs, &mut seen, 10, |s| s.closed);
    let exit_ev = seen
        .events
        .iter()
        .find_map(|e| match e {
            Event::Exit { code, signal, .. } => Some((*code, signal.clone())),
            _ => None,
        })
        .expect("expected Exit event");
    assert!(
        exit_ev.0.is_some() || exit_ev.1.is_some(),
        "expected real exit status after Resume, got unknown status (backstop None): {exit_ev:?}"
    );
}

/// Across an aborted brain upgrade with mid-kill terminals, `send_terms(Who::Candidate)` must not
/// clear `Term.known` for the running brain: exact exit status is preserved both when the killed
/// program exits during `Stage::Validating` and when it exits after `abort_upgrade` / `Resume`.
#[test]
fn aborted_brain_upgrade_mid_kill_preserves_exit_status() {
    use std::io::Read;

    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--kill-term-after-ms",
            "10000",
            "--kill-grace",
            "15",
            "--status-min-interval-ms",
            "20",
            "--status-interval-ms",
            "20",
        ],
        &[
            ("G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE", "cand-entered.fifo"),
            ("G3D_TERMD_TEST_CANDIDATE_HOLD_FILE", "cand-hold.fifo"),
        ],
    );
    let mut cand_gate = CandidateGate::new(&d.dir);
    let hup1_path = d.dir.join("hup1.fifo");
    let hup2_path = d.dir.join("hup2.fifo");
    let exit1_path = d.dir.join("exit1.fifo");
    let exit2_path = d.dir.join("exit2.fifo");
    let mut hup1_fd = sigcount::mkfifo_rw(&hup1_path);
    let mut hup2_fd = sigcount::mkfifo_rw(&hup2_path);
    let mut exit1_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit1_path)]);
    let mut exit2_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit2_path)]);

    let make_script = |hup: &std::path::Path, exit: &std::path::Path, code: u8| {
        format!(
            "got=0; trap 'trap \"\" HUP; got=1; kill $sp 2>/dev/null; printf h > \"{}\"' HUP; trap '' TERM; \
             sleep 60 & sp=$!; printf READY; while [ $got = 0 ]; do wait $sp 2>/dev/null; done; \
             dd bs=1 count=1 < '{}' >/dev/null 2>&1; exit {code}",
            hup.display(),
            exit.display()
        )
    };

    let mut obs1 = d.client();
    let mut obs2 = d.client();
    create(&mut obs1, "t_during", &["sh", "-c", &make_script(&hup1_path, &exit1_path, 42)], 80, 24);
    create(&mut obs2, "t_after", &["sh", "-c", &make_script(&hup2_path, &exit2_path, 43)], 80, 24);
    let _s1 = subscribe(&mut obs1, "t_during", Role::Watch, None);
    let _s2 = subscribe(&mut obs2, "t_after", Role::Watch, None);
    let mut seen1 = Seen::default();
    let mut seen2 = Seen::default();
    read_until(&mut obs1, &mut seen1, 10, |s| contains(&s.bytes, b"READY"));
    read_until(&mut obs2, &mut seen2, 10, |s| contains(&s.bytes, b"READY"));

    let mut asker = d.client();
    let mut sf = follow_status(&d);

    let spawn_killer = |sock: std::path::PathBuf, id: &'static str| {
        std::thread::spawn(move || {
            let mut k = Client::connect(&sock, "killer").unwrap();
            k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
            k.request::<Empty>(Op::Kill(Kill { id: id.into(), signal: Some("HUP".into()) }))
        })
    };
    let killer1 = spawn_killer(d.socket.clone(), "t_during");
    let killer2 = spawn_killer(d.socket.clone(), "t_after");

    let mut b = [0u8; 1];
    hup1_fd.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"h");
    hup2_fd.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"h");

    // Brain upgrade reaches `Stage::Validating` (after `send_terms(Who::Candidate)`).
    let _: UpgradeReply = asker.request(Op::Upgrade(Upgrade::default())).unwrap();
    cand_gate.wait_validating();

    // 1. `t_during` exits with code 42 while candidate is validating (before `abort_upgrade`).
    exit1_guard.release();
    wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t_during"));

    // 2. Abort the brain upgrade (`Resume`).
    cand_gate.abort();
    loop {
        let f = asker.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }

    // `t_during` must finish immediately on `Resume` with code 42.
    killer1.join().unwrap().expect("t_during kill succeeds after aborted brain upgrade");
    read_until(&mut obs1, &mut seen1, 10, |s| s.closed);
    assert!(
        seen1.events.iter().any(|e| matches!(e, Event::Exit { code: Some(42), signal: None, .. })),
        "t_during must preserve exit code 42 across Stage::Validating reap + abort: {:?}",
        seen1.events
    );

    // 3. `t_after` exits with code 43 after `abort_upgrade` / `Resume`.
    exit2_guard.release();
    killer2.join().unwrap().expect("t_after kill succeeds after aborted brain upgrade");
    read_until(&mut obs2, &mut seen2, 10, |s| s.closed);
    assert!(
        seen2.events.iter().any(|e| matches!(e, Event::Exit { code: Some(43), signal: None, .. })),
        "t_after must preserve exit code 43 across abort_upgrade: {:?}",
        seen2.events
    );
    assert!(!d.log().contains("the holder never reported"), "backstop must not fire:\n{}", d.log());
}

/// On namespace end with the brain gone (`Holder::end`), the holder drains the unread PTY master
/// until reap so a program flooding >64 KiB after catching `SIGHUP` finishes its write and exits
/// cleanly with one `SIGHUP` instead of blocking in `write(2)` until `SIGKILL`.
#[test]
fn namespace_end_drains_flooding_program_for_clean_exit() {
    let mut d = Daemon::start_env(
        &["--idle-exit", "0", "--kill-term-after-ms", "10000", "--kill-grace", "5"],
        &[("G3D_TERMD_TEST_BRAIN_HANG_FILE", "brain-hang")],
    );
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    let brain_pid = c.welcome.pid.unwrap();
    spawn_sigcount_leaf_extra(
        &mut c,
        "t",
        &event_path,
        &exit_path,
        &res_path,
        "N",
        &[("TEST_SIGCOUNT_POST_SIG_FLOOD_BYTES", "262144")],
    );
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    std::fs::write(d.dir.join("brain-hang"), b"").unwrap();
    unsafe { libc::kill(brain_pid as i32, libc::SIGKILL) };
    assert!(c.next_frame().is_err(), "expected EOF after brain SIGKILL");
    unsafe { libc::kill(d.pid() as i32, libc::SIGTERM) };

    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PH");
    exit_guard.release();
    let st = d.child.take().unwrap().wait().unwrap();
    assert!(st.success(), "holder exited with {st}\n{}", d.log());
    assert!(!d.log().contains("SIGKILL"), "flooding program must exit cleanly without SIGKILL:\n{}", d.log());

    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["write_ok"], 1, "256 KiB post-HUP write must complete: {res:?}");
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open until reap: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP: {res:?}");
    assert_eq!(res["term"], 0, "clean exit before TERM escalation: {res:?}");
}

/// After a brain crash mid-kill, the holder drains the unread PTY master until reap so a program
/// flooding >64 KiB after catching `SIGHUP` finishes cleanly with one `SIGHUP` (not `SIGKILL`).
#[test]
fn brain_crash_mid_kill_drains_flooding_program_for_clean_exit() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--kill-term-after-ms",
        "10000",
        "--kill-grace",
        "5",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain_pid = c.welcome.pid.unwrap();
    spawn_sigcount_leaf_extra(
        &mut c,
        "t",
        &event_path,
        &exit_path,
        &res_path,
        "N",
        &[("TEST_SIGCOUNT_POST_SIG_FLOOD_BYTES", "262144")],
    );
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    let sock = d.socket.clone();
    let killer = std::thread::spawn(move || {
        let mut k = Client::connect(&sock, "killer").unwrap();
        k.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        k.request::<Empty>(Op::Kill(Kill { id: "t".into(), signal: Some("HUP".into()) }))
    });
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PH");

    unsafe { libc::kill(brain_pid as i32, libc::SIGKILL) };
    let mut c2 = d.reconnect(&instance);
    assert_eq!(c2.welcome.generation, Some(2));
    let mut sf = follow_status(&d);
    exit_guard.release();
    let doc = wait_status(&mut sf, |st| st.daemon.closes.iter().any(|cl| cl.id == "t"));
    let _ = killer.join().unwrap();

    let close = doc.daemon.closes.iter().find(|cl| cl.id == "t").unwrap();
    assert!(
        !close.steps.iter().any(|s| s.signal == "KILL"),
        "flooding program must exit cleanly without SIGKILL: {close:?}\n{}",
        d.log()
    );
    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["write_ok"], 1, "256 KiB post-HUP write must complete: {res:?}");
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open until reap: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP: {res:?}");
    assert_eq!(res["term"], 0, "clean exit before TERM escalation: {res:?}");
    let _: ListReply = c2.request(Op::List).unwrap();
}

/// On an owner-thread panic (`Owner::abandon`), `abandon` drains its PTY master dup while waiting
/// for `Exited` so a program flooding >64 KiB after catching `SIGHUP` finishes cleanly with code 0
/// and one `SIGHUP` instead of blocking in `write(2)` until `SIGKILL`.
#[test]
fn owner_abandon_drains_flooding_program_for_clean_exit() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "10000", "--kill-grace", "5"]);
    let event_path = d.dir.join("ev.fifo");
    let exit_path = d.dir.join("exit.fifo");
    let res_path = d.dir.join("p.res");
    let mut ev_fd = sigcount::mkfifo_rw(&event_path);
    let mut exit_guard = sigcount::ExitGuard::new(vec![sigcount::mkfifo_rw(&exit_path)]);

    let mut c = d.client();
    spawn_sigcount_leaf_extra(
        &mut c,
        "t",
        &event_path,
        &exit_path,
        &res_path,
        "N",
        &[("TEST_SIGCOUNT_POST_SIG_FLOOD_BYTES", "262144")],
    );
    let sub = subscribe(&mut c, "t", Role::Own, None);
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PR");

    c.input(sub.handle, b"\x00g3d-termd-test-panic\x00").unwrap();
    assert_eq!(sigcount::read_event(&mut ev_fd), *b"PH");
    exit_guard.release();

    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    assert!(
        seen.events.iter().any(|e| matches!(e, Event::Exit { code: Some(0), signal: None, .. })),
        "flooding program must exit cleanly with code 0 (not SIGKILL): {:?}",
        seen.events
    );
    let res = sigcount::parse_result(&res_path);
    assert_eq!(res["write_ok"], 1, "256 KiB post-HUP write must complete: {res:?}");
    assert_eq!(res["pty_hup"], 0, "PTY master must stay open until reap: {res:?}");
    assert_eq!(res["hup"], 1, "expected exactly 1 SIGHUP: {res:?}");
    assert_eq!(res["term"], 0, "clean exit before TERM escalation: {res:?}");
}

#[test]
fn daemon_version_and_json_report_build_revision_offline() {
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_g3d-termd");

    let plain = Command::new(bin)
        .env("G3D_TERMD_SOCKET", "/nonexistent/ver-ignored.sock")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(plain.status.success(), "g3d-termd --version failed: {}", String::from_utf8_lossy(&plain.stderr));
    assert_eq!(String::from_utf8_lossy(&plain.stdout).trim(), format!("g3d-termd {}", g3d::DISPLAY_VERSION));

    let json = Command::new(bin)
        .env("G3D_TERMD_SOCKET", "/nonexistent/ver-ignored.sock")
        .args(["--version", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(json.status.success(), "g3d-termd --version --json failed: {}", String::from_utf8_lossy(&json.stderr));
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).expect("valid version JSON");
    assert_eq!(v["daemon"].as_str(), Some(concat!("g3d-termd/", env!("CARGO_PKG_VERSION"))));
    assert_eq!(v["version"].as_str(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(v["proto"], serde_json::json!(g3d_wire::PROTO));
    assert_eq!(v["hold"], serde_json::json!(g3d_hold::HOLD));
    let info = g3d::BuildInfo::current();
    if info.build_revision.is_empty() {
        assert!(!info.local_changes, "no-VCS build must not report local_changes");
        assert!(v.get("build_revision").is_none(), "empty build_revision must be omitted from JSON: {v}");
    } else {
        assert_eq!(info.build_revision.len(), 40, "expected 40-hex git SHA: {:?}", info.build_revision);
        assert!(info.build_revision.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(v["build_revision"].as_str(), Some(g3d::BUILD_REVISION));
    }
    assert_eq!(v["local_changes"].as_bool(), Some(g3d::LOCAL_CHANGES));

    // `--json` alone without `--version` is rejected by clap.
    let bad = Command::new(bin).arg("--json").stdin(Stdio::null()).output().unwrap();
    assert!(!bad.status.success(), "--json without --version must fail");
}
