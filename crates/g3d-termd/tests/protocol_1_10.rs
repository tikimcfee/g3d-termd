//! Integration tests for protocol 1.10 (`state_table` / `EVENT state`, `suspend`, close ring).
//! Every test is event-driven and sleep-free.

mod common;

use common::{Daemon, Seen, contains, create, read_until, stalled_client, sub_req};
use g3d::{Client, ClientError};
use g3d_wire::frame::ty;
use g3d_wire::msg::*;
use std::io::Write;
use std::time::{Duration, Instant};

fn sub_1_10(id: &str, mode: Mode, role: Role, size: Option<(u16, u16)>) -> Subscribe {
    Subscribe {
        id: id.into(),
        mode,
        role,
        history_rows: None,
        flow: None,
        cols: size.map(|s| s.0),
        rows: size.map(|s| s.1),
        if_vacant: None,
        transient: None,
        lease: None,
        viewport: None,
        state_events: Some(true),
        suspended: None,
    }
}

fn is_legacy_replaced(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Owner { .. }
            | Event::Role { .. }
            | Event::Size { .. }
            | Event::Writer { .. }
            | Event::Modes(_)
            | Event::Title { .. }
            | Event::Pwd { .. }
    )
}

/// Sends `sync` on `c` for `handle` as an owner-thread ordering barrier (strictly ordered behind
/// every earlier op that already ran on that terminal's owner thread), returning all `EVENT`s for
/// `handle` that arrived ahead of the `sync` reply.
fn drain_events_for(c: &mut Client, handle: u32) -> Vec<Event> {
    let _: SyncReply = c.request(Op::Sync(HandleOnly { handle })).unwrap();
    c.take_backlog()
        .into_iter()
        .filter(|f| f.ty == ty::EVENT && f.stream == handle)
        .map(|f| serde_json::from_slice::<Event>(&f.payload).unwrap())
        .collect()
}

fn drain_states(c: &mut Client, handle: u32) -> Vec<StateEvent> {
    let evs = drain_events_for(c, handle);
    assert!(
        !evs.iter().any(is_legacy_replaced),
        "state_events: true handle received replaced legacy event(s): {evs:?}"
    );
    evs.into_iter()
        .filter_map(|e| match e {
            Event::State(s) => Some(*s),
            _ => None,
        })
        .collect()
}

fn wait_status(sf: &mut Client, mut pred: impl FnMut(&Status) -> bool) -> Status {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "timed out waiting for status condition");
        let f = sf.next_frame().unwrap();
        if f.ty == ty::EVENT
            && f.stream == 0
            && let Ok(Event::Status(st)) = serde_json::from_slice::<Event>(&f.payload)
            && pred(&st)
        {
            return *st;
        }
    }
}

/// (1.10, feature `state_table`) Verifies:
/// - `EVENT state` strictly precedes `REPAINT` on subscribe and on scrollback-pulling resize, and
///   strictly precedes `OUTPUT` when a chunk changes `title`/`pwd`/`modes`.
/// - A2 replacement: opted-in handles receive zero `owner`/`role`/`size`/`writer`/`modes`/`title`/
///   `pwd` events across every transition, while still receiving `bell`, `exit(ver)`, `closed(ver)`.
/// - Closed `reason` enum across `take`, `release`, `recall`, `upgrade`, `exit`.
/// - 1.9 sibling on the same terminal keeps exact 1.9 events (no `EVENT state`, no `ver` on exit/closed).
/// - Brain upgrade resets `state_ver` to 1 in `generation + 1`.
#[test]
fn state_events_replaces_legacy_orders_before_repaint_and_output_and_resets_on_upgrade() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "30"]);
    let mut a = Client::connect(&d.socket, "viewer-a").unwrap();
    let mut b = Client::connect(&d.socket, "viewer-b").unwrap();
    let mut legacy = Client::connect(&d.socket, "legacy-19").unwrap();
    for cli in [&mut a, &mut b, &mut legacy] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    assert_eq!(a.welcome.proto, PROTO);
    assert!(a.welcome.features.iter().any(|f| f == "state_table"));
    let a_conn = a.welcome.conn.expect("a WELCOME.conn");
    let b_conn = b.welcome.conn.expect("b WELCOME.conn");
    let gen1 = a.welcome.generation.expect("generation");

    let gate = d.dir.join("state-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Script writes scrollback + READY, then waits on FIFO for stage 1 (title + pwd + alt + bell + text),
    // then waits on FIFO for stage 2 (clean exit 7).
    let script = format!(
        "stty raw -echo; \
         i=1; while [ $i -le 30 ]; do printf 'LINE_%02d\\r\\n' $i; i=$((i+1)); done; \
         printf 'READY\\r\\n'; \
         read -r _ < '{}'; \
         printf '\\033]2;work-title\\007\\033]7;file://host/srv/work\\007\\033[?1049h\\007ALT_BODY'; \
         read -r _ < '{}'; \
         exit 7",
        gate.display(),
        gate.display(),
    );
    let created = create(&mut a, "t", &["sh", "-c", &script], 40, 10);
    let created_at = a.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;
    assert!(created_at > 0);

    // 1. Initial subscribe: 1.10 receives `EVENT state` strictly BEFORE `REPAINT`; 1.9 receives
    //    `REPAINT` then legacy events and ZERO `EVENT state`.
    let sa: SubscribeReply = a.request(Op::Subscribe(sub_1_10("t", Mode::Raw, Role::Attach, None))).unwrap();
    assert_eq!(sa.handle, created.handle);
    let mut seen_a = Seen::default();
    read_until(&mut a, &mut seen_a, 10, |s| contains(&s.bytes, b"READY") && !s.repaints.is_empty());
    let state_idx = seen_a.trace.iter().position(|t| t == "state").expect("initial EVENT state");
    let repaint_idx = seen_a.trace.iter().position(|t| t.starts_with("repaint@")).expect("initial REPAINT");
    assert!(state_idx < repaint_idx, "initial EVENT state must strictly precede REPAINT: {:?}", seen_a.trace);
    assert!(!seen_a.events.iter().any(is_legacy_replaced), "1.10 handle got legacy events: {:?}", seen_a.events);
    let init_st = match &seen_a.events[0] {
        Event::State(s) => s.as_ref().clone(),
        other => panic!("expected initial State, got {other:?}"),
    };
    assert_eq!(init_st.ver, 1);
    assert_eq!(init_st.generation, gen1);
    assert_eq!(init_st.created_at, created_at);
    assert_eq!((init_st.cols, init_st.rows), (40, 10));
    assert_eq!(init_st.owner, None);
    assert_eq!(init_st.last_writer, None);
    assert_eq!(
        init_st.you,
        StateYou { conn: a_conn, role: Role::Attach, transient: false, lease: None, viewport: None, suspended: false }
    );
    assert_eq!(init_st.reason, None);

    // Sibling 1.10 subscriber `b` and legacy 1.9 subscriber `legacy`.
    let sb: SubscribeReply = b.request(Op::Subscribe(sub_1_10("t", Mode::Raw, Role::Attach, None))).unwrap();
    let mut seen_b = Seen::default();
    read_until(&mut b, &mut seen_b, 5, |s| !s.repaints.is_empty());
    assert!(
        seen_b.trace.iter().position(|t| t == "state").unwrap()
            < seen_b.trace.iter().position(|t| t.starts_with("repaint@")).unwrap()
    );

    let _sl: SubscribeReply = legacy.request(sub_req("t", Mode::Raw, Role::Watch, None, None)).unwrap();
    let mut seen_leg = Seen::default();
    read_until(&mut legacy, &mut seen_leg, 5, |s| {
        !s.repaints.is_empty() && s.events.contains(&Event::Writer { writer: None })
    });
    assert!(!seen_leg.events.iter().any(|e| matches!(e, Event::State(_))), "1.9 client must never get EVENT state");

    // 2. Scrollback-pulling resize via durable `take`: `EVENT state` (reason: take) strictly before resize `REPAINT`.
    seen_a.trace.clear();
    seen_a.events.clear();
    seen_a.repaints.clear();
    seen_b.trace.clear();
    seen_b.events.clear();
    seen_b.repaints.clear();
    let _: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(60), rows: Some(15), ..Default::default() })).unwrap();
    for (cli, seen, who) in [(&mut a, &mut seen_a, "a"), (&mut b, &mut seen_b, "b")] {
        read_until(cli, seen, 5, |s| !s.repaints.is_empty());
        let si = seen.trace.iter().position(|t| t == "state").unwrap_or_else(|| panic!("{who}: no state"));
        let ri = seen
            .trace
            .iter()
            .position(|t| t.starts_with("repaint@"))
            .unwrap_or_else(|| panic!("{who}: no resize repaint"));
        assert!(si < ri, "{who}: EVENT state must precede resize REPAINT: {:?}", seen.trace);
        assert!(!seen.events.iter().any(is_legacy_replaced), "{who}: legacy event leaked: {:?}", seen.events);
        let st = match seen.events.iter().find(|e| matches!(e, Event::State(_))).unwrap() {
            Event::State(s) => s.as_ref(),
            _ => unreachable!(),
        };
        assert_eq!(st.ver, 2);
        assert_eq!((st.cols, st.rows), (60, 15));
        assert_eq!(st.reason, Some(StateReason::Take));
        assert_eq!(st.owner, Some(OwnerInfo { conn: a_conn, client: "viewer-a".into(), transient: false }));
    }

    // 3. Program writes title + pwd + alt screen + bell + ALT_BODY in one burst.
    //    `EVENT state` must strictly precede the `OUTPUT` carrying `ALT_BODY`, and `Bell` still flows.
    seen_a.trace.clear();
    seen_a.events.clear();
    seen_a.output.clear();
    gate_fd.write_all(b"go\n").unwrap();
    read_until(&mut a, &mut seen_a, 5, |s| contains(&s.output, b"ALT_BODY") && s.events.contains(&Event::Bell));
    assert!(!seen_a.events.iter().any(is_legacy_replaced), "legacy event leaked: {:?}", seen_a.events);
    let st_pos = seen_a.trace.iter().position(|t| t == "state").expect("EVENT state for title/pwd/modes");
    let out_pos = seen_a.trace.iter().position(|t| t.starts_with("output@")).expect("OUTPUT for ALT_BODY");
    assert!(st_pos < out_pos, "EVENT state must precede OUTPUT at the new state: {:?}", seen_a.trace);
    let eff_st = seen_a
        .events
        .iter()
        .filter_map(|e| match e {
            Event::State(s) => Some(s.as_ref()),
            _ => None,
        })
        .next_back()
        .unwrap();
    assert_eq!(eff_st.title, "work-title");
    assert_eq!(eff_st.pwd, "file://host/srv/work");
    assert!(eff_st.modes.alt);
    assert_eq!(eff_st.reason, None);
    let mut ver = eff_st.ver;
    assert!(ver >= 3);
    // Drain `b` so backlog is clean.
    read_until(&mut b, &mut seen_b, 5, |s| contains(&s.output, b"ALT_BODY") && s.events.contains(&Event::Bell));
    assert!(!seen_b.events.iter().any(is_legacy_replaced));

    // 4. Writer change (`INPUT` from `b`), transient `take` (lease private to `b`), `unsubscribe` +
    //    `recall` (`StateReason::Recall`), and `release` (`StateReason::Release`).
    b.input(sb.handle, b"x").unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let a_states = drain_states(&mut a, sa.handle);
    assert_eq!(a_states.len(), 1);
    ver += 1;
    assert_eq!(a_states[0].ver, ver);
    assert_eq!(a_states[0].last_writer, Some(WriterInfo { conn: b_conn, client: "viewer-b".into() }));
    assert_eq!(a_states[0].reason, None);
    let _ = drain_states(&mut b, sb.handle);

    // Transient take by `b`: `b` sees `you.lease == Some(tok)`, `a` sees `you.lease == None` and `you.role == Attach`.
    let tk_tr: TakeReply = b
        .request(Op::Take(Take {
            handle: sb.handle,
            cols: Some(50),
            rows: Some(12),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let tok = tk_tr.lease.clone().expect("transient lease token");
    ver += 1;
    let a_tr = drain_states(&mut a, sa.handle);
    let b_tr = drain_states(&mut b, sb.handle);
    assert_eq!(a_tr.len(), 1);
    assert_eq!(b_tr.len(), 1);
    assert_eq!(a_tr[0].ver, ver);
    assert_eq!(a_tr[0].reason, Some(StateReason::Take));
    assert_eq!(a_tr[0].you.role, Role::Attach);
    assert!(!a_tr[0].you.transient);
    assert_eq!(a_tr[0].you.lease, None, "lease token must never leak to non-lessee");
    assert_eq!(b_tr[0].ver, ver);
    assert_eq!(b_tr[0].reason, Some(StateReason::Take));
    assert_eq!(b_tr[0].you.role, Role::Own);
    assert!(b_tr[0].you.transient);
    assert_eq!(b_tr[0].you.lease.as_deref(), Some(tok.as_str()));

    // `b` unsubscribes -> transient restore reinstates `a` (`StateReason::Release`) and clears `last_writer` in ONE bump.
    let _: Empty = b.request(Op::Unsubscribe(HandleOnly { handle: sb.handle })).unwrap();
    ver += 1;
    let a_rest = drain_states(&mut a, sa.handle);
    assert_eq!(a_rest.len(), 1, "unsubscribe must coalesce writer clear + lease restore: {a_rest:?}");
    assert_eq!(a_rest[0].ver, ver);
    assert_eq!(a_rest[0].reason, Some(StateReason::Release));
    assert_eq!((a_rest[0].cols, a_rest[0].rows), (60, 15));
    assert_eq!(a_rest[0].you.role, Role::Own);
    assert_eq!(a_rest[0].last_writer, None);

    // `b` re-subscribes as Attach and recalls its lease -> `StateReason::Recall`.
    let sb2: SubscribeReply = b.request(Op::Subscribe(sub_1_10("t", Mode::None, Role::Attach, None))).unwrap();
    let b_init = drain_states(&mut b, sb2.handle);
    assert_eq!(b_init.len(), 1);
    assert_eq!(b_init[0].ver, ver);
    let _: TakeReply = b
        .request(Op::Take(Take {
            handle: sb2.handle,
            cols: Some(48),
            rows: Some(14),
            if_vacant: Some(true),
            transient: Some(true),
            lease: Some(tok.clone()),
            recall: Some(true),
        }))
        .unwrap();
    ver += 1;
    let a_rec = drain_states(&mut a, sa.handle);
    let b_rec = drain_states(&mut b, sb2.handle);
    assert_eq!(a_rec.len(), 1);
    assert_eq!(b_rec.len(), 1);
    assert_eq!(a_rec[0].ver, ver);
    assert_eq!(a_rec[0].reason, Some(StateReason::Recall));
    assert_eq!(b_rec[0].reason, Some(StateReason::Recall));
    assert_eq!(b_rec[0].you.lease.as_deref(), Some(tok.as_str()));

    // 5. Real brain upgrade while `b` holds transient lease:
    //    `TermOp::Cut` emits `EVENT state(reason: Some(StateReason::Upgrade))` before `ERROR restart`,
    //    and in `generation + 1`, `state_ver` resets to 1.
    let mut upg = Client::connect(&d.socket, "upgrader").unwrap();
    upg.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: UpgradeReply = upg.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    let mut got_upgrade_state = false;
    let mut got_restart_err = false;
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        match b.next_frame() {
            Ok(f) if f.ty == ty::EVENT && f.stream == sb2.handle => {
                let ev: Event = serde_json::from_slice(&f.payload).unwrap();
                assert!(!is_legacy_replaced(&ev), "legacy event on cut: {ev:?}");
                if let Event::State(st) = ev {
                    assert_eq!(st.reason, Some(StateReason::Upgrade));
                    assert_eq!(st.you.role, Role::Attach);
                    assert!(!st.you.transient);
                    assert_eq!(st.you.lease, None);
                    assert_eq!((st.cols, st.rows), (60, 15));
                    got_upgrade_state = true;
                }
            }
            Ok(f) if f.ty == ty::ERROR => {
                let e: WireError = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(e.code, code::RESTART);
                got_restart_err = true;
                break;
            }
            Ok(_) => {}
            Err(ClientError::Wire(e)) if e.code == code::RESTART => {
                got_restart_err = true;
                break;
            }
            Err(ClientError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => panic!("unexpected error on upgrade cut: {e}"),
        }
    }
    assert!(got_upgrade_state, "expected EVENT state(reason: upgrade) before ERROR restart");
    assert!(got_restart_err, "expected ERROR restart on upgrade");
    drop(a);
    drop(b);
    drop(legacy);
    drop(upg);

    // Reconnect to generation 2 (wait for new brain by connecting cleanly via Status/HELLO).
    let mut a2 = loop {
        match Client::connect(&d.socket, "viewer-a2") {
            Ok(c) if c.welcome.generation == Some(gen1 + 1) => break c,
            Ok(_) | Err(_) => std::thread::yield_now(),
        }
    };
    let mut leg2 = Client::connect(&d.socket, "legacy-19-2").unwrap();
    for cli in [&mut a2, &mut leg2] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let sa2: SubscribeReply = a2.request(Op::Subscribe(sub_1_10("t", Mode::None, Role::Attach, None))).unwrap();
    let init2 = drain_states(&mut a2, sa2.handle);
    assert_eq!(init2.len(), 1);
    assert_eq!(init2[0].ver, 1, "state_ver must reset to 1 in new brain generation");
    assert_eq!(init2[0].generation, gen1 + 1);
    assert_eq!(init2[0].created_at, created_at);

    let _sl2: SubscribeReply = leg2.request(sub_req("t", Mode::None, Role::Watch, None, None)).unwrap();
    let _ = drain_events_for(&mut leg2, sa2.handle);

    // 6. Program exits with code 7:
    //    1.10 handle gets `EVENT state(ver: 2, reason: exit)` -> `Exit { code: 7, ver: Some(2) }` -> `Closed { ver: Some(2) }`.
    //    1.9 handle gets `Exit { code: 7, ver: None }` -> `Closed { ver: None }` and zero `EVENT state`.
    gate_fd.write_all(b"exit\n").unwrap();
    let mut seen_a2 = Seen::default();
    read_until(&mut a2, &mut seen_a2, 10, |s| s.closed);
    assert!(!seen_a2.events.iter().any(is_legacy_replaced), "legacy event on exit: {:?}", seen_a2.events);
    let n = seen_a2.events.len();
    assert!(n >= 3, "expected state + exit + closed, got {:?}", seen_a2.events);
    match &seen_a2.events[n - 3] {
        Event::State(s) => {
            assert_eq!(s.ver, 2);
            assert_eq!(s.reason, Some(StateReason::Exit));
        }
        other => panic!("expected final EVENT state(exit), got {other:?}"),
    }
    match &seen_a2.events[n - 2] {
        Event::Exit { code, signal, ver, .. } => {
            assert_eq!((*code, signal.as_deref(), *ver), (Some(7), None, Some(2)));
        }
        other => panic!("expected Exit(ver=2), got {other:?}"),
    }
    assert_eq!(seen_a2.events[n - 1], Event::Closed { ver: Some(2) });

    let mut seen_leg2 = Seen::default();
    read_until(&mut leg2, &mut seen_leg2, 10, |s| s.closed);
    assert!(!seen_leg2.events.iter().any(|e| matches!(e, Event::State(_))));
    let ln = seen_leg2.events.len();
    match &seen_leg2.events[ln - 2] {
        Event::Exit { code, signal, ver, .. } => {
            assert_eq!((*code, signal.as_deref(), *ver), (Some(7), None, None));
        }
        other => panic!("expected legacy Exit(ver=None), got {other:?}"),
    }
    assert_eq!(seen_leg2.events[ln - 1], Event::Closed { ver: None });
}

/// (1.10, A1) Per-subscriber `you`-only changes (`viewport`) bump `state_ver` and emit `EVENT state`
/// ONLY to the affected subscriber; sibling subscribers receive zero frames and observe a non-dense
/// `ver` jump on the next terminal-wide change.
#[test]
fn state_events_you_only_viewport_is_scoped_and_non_dense() {
    let d = Daemon::start();
    let mut a = Client::connect(&d.socket, "sub-a").unwrap();
    let mut b = Client::connect(&d.socket, "sub-b").unwrap();
    for cli in [&mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    create(&mut a, "t", &["sleep", "100"], 80, 24);

    let sa: SubscribeReply = a.request(Op::Subscribe(sub_1_10("t", Mode::None, Role::Attach, None))).unwrap();
    let sb: SubscribeReply = b.request(Op::Subscribe(sub_1_10("t", Mode::None, Role::Attach, None))).unwrap();
    assert_eq!(drain_states(&mut a, sa.handle)[0].ver, 1);
    assert_eq!(drain_states(&mut b, sb.handle)[0].ver, 1);

    // `a` updates its viewport -> `a` gets ver 2 with its viewport; `b` receives ZERO frames.
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 100, rows: 30 })).unwrap();
    let a_vp = drain_states(&mut a, sa.handle);
    assert_eq!(a_vp.len(), 1);
    assert_eq!(a_vp[0].ver, 2);
    assert_eq!(a_vp[0].you.viewport, Some(Size { cols: 100, rows: 30 }));
    assert_eq!(a_vp[0].reason, None);
    assert!(drain_events_for(&mut b, sb.handle).is_empty(), "sibling must not wake on other sub's viewport");

    // Repeating identical viewport is a no-op (no bump, no event).
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 100, rows: 30 })).unwrap();
    assert!(drain_events_for(&mut a, sa.handle).is_empty(), "no-op viewport must not emit");

    // Next terminal-wide change (`take` by `a`) lands at ver 3: `b` jumps 1 -> 3 (non-dense).
    let _: TakeReply = a.request(Op::Take(Take { handle: sa.handle, ..Default::default() })).unwrap();
    let a_tk = drain_states(&mut a, sa.handle);
    let b_tk = drain_states(&mut b, sb.handle);
    assert_eq!(a_tk.len(), 1);
    assert_eq!(b_tk.len(), 1);
    assert_eq!(a_tk[0].ver, 3);
    assert_eq!(b_tk[0].ver, 3, "sibling must see non-dense jump 1 -> 3");
    assert_eq!(a_tk[0].you.viewport, Some(Size { cols: 100, rows: 30 }));
    assert_eq!(b_tk[0].you.viewport, None);
    assert_eq!(a_tk[0].reason, Some(StateReason::Take));
    assert_eq!(b_tk[0].reason, Some(StateReason::Take));

    // Durable self-take with resize bumps `state_ver` (unlike `owner_seq`) with `reason: None`.
    let _: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(90), rows: Some(25), ..Default::default() })).unwrap();
    let a_rs = drain_states(&mut a, sa.handle);
    let b_rs = drain_states(&mut b, sb.handle);
    assert_eq!(a_rs.len(), 1);
    assert_eq!(b_rs.len(), 1);
    assert_eq!(a_rs[0].ver, 4);
    assert_eq!(b_rs[0].ver, 4);
    assert_eq!((b_rs[0].cols, b_rs[0].rows), (90, 25));
    assert_eq!(b_rs[0].reason, None);

    // Plain `resize` bumps `state_ver` with `reason: None`.
    let _: Empty = a.request(Op::Resize(Resize { handle: sa.handle, cols: 85, rows: 22 })).unwrap();
    let b_rz = drain_states(&mut b, sb.handle);
    assert_eq!(b_rz.len(), 1);
    assert_eq!(b_rz[0].ver, 5);
    assert_eq!((b_rz[0].cols, b_rz[0].rows), (85, 22));
    assert_eq!(b_rz[0].reason, None);
}

/// (1.10, Flow control) A lagging `state_events: true` lossy subscriber drops routine `EVENT state`
/// frames while lagging and on resync receives `Lagged` -> `EVENT state` (at current `ver`, no bump)
/// -> `REPAINT` strictly in that order, with zero legacy events.
#[test]
fn state_events_lag_resync_emits_state_strictly_before_repaint() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--lossy-queue",
        "16384",
        "--status-min-interval-ms",
        "10",
        "--status-interval-ms",
        "10",
    ]);
    let mut c = stalled_client(&d);
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    let mut sf = Client::connect(&d.socket, "status-follow").unwrap();
    for cli in [&mut c, &mut ctrl, &mut sf] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(10) })).unwrap();

    let gate = d.dir.join("lag-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Flood enough bytes (~1.3 MiB) to saturate the Unix socket kernel buffer AND `lossy_queue`,
    // emitting title changes mid-flood so `c` is still blocked in `poll_write` when `final-title` lands.
    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; read -r _ < '{}'; \
         printf '\\033]2;mid-flood\\007'; \
         yes '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef' | head -n 20000; \
         printf '\\033]2;final-title\\007\\033[?2004hDONE\\r\\n'; \
         exec sleep 100",
        gate.display(),
    );
    create(&mut ctrl, "t", &["sh", "-c", &script], 80, 24);
    let _sc: SubscribeReply = c.request(Op::Subscribe(sub_1_10("t", Mode::Raw, Role::Attach, None))).unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let _ = seen.events.drain(..);
    let _ = seen.trace.drain(..);
    let _ = seen.repaints.drain(..);

    // Also attach a `Mode::None` 1.10 observer on `ctrl` (never lags) so we know the exact final `state_ver`.
    let sctrl: SubscribeReply = ctrl.request(Op::Subscribe(sub_1_10("t", Mode::None, Role::Watch, None))).unwrap();
    let _ = drain_states(&mut ctrl, sctrl.handle);

    // Release the flood while `c` is NOT reading; wait event-driven via `status_follow` for `c` to lag
    // and via `ctrl` for the flood to reach `final-title`.
    gate_fd.write_all(b"go\n").unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.subscribers.iter().any(|s| s.lagging)));
    let mut ctrl_seen = Seen::default();
    read_until(&mut ctrl, &mut ctrl_seen, 15, |s| {
        s.events.iter().any(|e| matches!(e, Event::State(st) if st.title == "final-title" && st.modes.bracketed_paste))
    });
    let ctrl_states = drain_states(&mut ctrl, sctrl.handle);
    let final_ver = ctrl_seen
        .events
        .iter()
        .filter_map(|e| match e {
            Event::State(s) => Some(s.ver),
            _ => None,
        })
        .chain(ctrl_states.iter().map(|s| s.ver))
        .max()
        .expect("ctrl saw final EVENT state");

    // Now drain `c` until resync completes (`lagged` -> `state` -> `repaint@seq`) and reaches `DONE`.
    read_until(&mut c, &mut seen, 15, |s| {
        s.events.iter().any(|e| matches!(e, Event::Lagged { .. }))
            && s.events
                .iter()
                .any(|e| matches!(e, Event::State(st) if st.title == "final-title" && st.modes.bracketed_paste))
            && contains(&s.bytes, b"DONE")
    });
    assert!(!seen.events.iter().any(is_legacy_replaced), "legacy event leaked on lag resync: {:?}", seen.events);
    let lagged_seqs: Vec<u64> = seen
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Lagged { seq, .. } => Some(*seq),
            _ => None,
        })
        .collect();
    assert!(!lagged_seqs.is_empty(), "expected at least one lagged event");
    let lag_positions: Vec<usize> =
        seen.trace.iter().enumerate().filter_map(|(idx, t)| (t == "lagged").then_some(idx)).collect();
    assert_eq!(lag_positions.len(), lagged_seqs.len());
    // Every `lagged` is followed by `state` (or another `lagged` if superseded before draining —
    // never `repaint` or `output`), and the final `lagged` completes with `lagged` -> `state` ->
    // `repaint@seq`.
    for &lag_pos in &lag_positions {
        let next = seen.trace.get(lag_pos + 1).map(String::as_str);
        assert!(
            matches!(next, Some("state" | "lagged")),
            "EVENT state (or a superseding lagged) must follow lagged, never REPAINT/OUTPUT: {:?}",
            &seen.trace[lag_pos..]
        );
    }
    let last_lag_pos = *lag_positions.last().unwrap();
    let last_lag_seq = *lagged_seqs.last().unwrap();
    assert_eq!(
        seen.trace.get(last_lag_pos + 1).map(String::as_str),
        Some("state"),
        "EVENT state must immediately follow final lagged: {:?}",
        &seen.trace[last_lag_pos..]
    );
    assert_eq!(
        seen.trace.get(last_lag_pos + 2).map(String::as_str),
        Some(format!("repaint@{last_lag_seq}").as_str()),
        "REPAINT must immediately follow final resync EVENT state: {:?}",
        &seen.trace[last_lag_pos..]
    );
    let last_st = seen
        .events
        .iter()
        .filter_map(|e| match e {
            Event::State(s) => Some(s.as_ref()),
            _ => None,
        })
        .next_back()
        .expect("resync EVENT state");
    assert_eq!(last_st.title, "final-title");
    assert!(last_st.modes.bracketed_paste);
    assert_eq!(last_st.ver, final_ver, "resync must restate current ver without bumping it");
    assert_eq!(last_st.reason, None);
}

/// (1.10, feature `suspend`) Per-handle suspend:
/// - Unblocks a `BLOCK_HIGH`-paused blocking owner immediately (demotes `Block -> Lossy`).
/// - Produces zero frames (`OUTPUT`, `REPAINT`, `bell`, routine `EVENT state` including own
///   `viewport`) during busy PTY output and state changes.
/// - Preserves `role`, active transient `lease`, and `prior_owner` reinstatement while suspended.
/// - On unsuspend, restores `flow: Block`, bumps `state_ver`, and delivers one keep `EVENT state`
///   strictly ahead of `REPAINT`, followed by gap-free `OUTPUT`.
#[test]
fn suspend_per_handle_zero_frames_unblocks_pty_preserves_role_lease_and_repaints_on_unsuspend() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--block-high",
        "4096",
        "--block-low",
        "1024",
        "--status-min-interval-ms",
        "10",
        "--status-interval-ms",
        "10",
    ]);
    let mut a = stalled_client(&d);
    let mut b = Client::connect(&d.socket, "sibling-b").unwrap();
    let mut sf = Client::connect(&d.socket, "status-follow").unwrap();
    for cli in [&mut a, &mut b, &mut sf] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    assert!(a.welcome.features.iter().any(|f| f == "suspend"));
    let a_conn = a.welcome.conn.expect("a conn");
    let b_conn = b.welcome.conn.expect("b conn");
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(10) })).unwrap();

    let gate = d.dir.join("susp-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let mut gate_fd = std::fs::OpenOptions::new().read(true).write(true).open(&gate).unwrap();

    // Stage 1: flood enough to hit `block_high` (16 KiB) on stalled owner `a`.
    // Stage 2: while `a` is suspended, emit title + mode + bell + BURST2_DONE.
    // Stage 3: after `a` unsuspends, emit AFTER_UNSUSPEND.
    let script = format!(
        "stty raw -echo; printf 'READY\\r\\n'; \
         read -r _ < '{}'; \
         yes 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA' | head -n 12000; \
         printf 'FLOOD1_DONE\\r\\n'; \
         read -r _ < '{}'; \
         printf '\\033]2;while-susp\\007\\033[?2004h\\007BURST2_DONE\\r\\n'; \
         read -r _ < '{}'; \
         printf 'AFTER_UNSUSPEND\\r\\n'; \
         exec sleep 100",
        gate.display(),
        gate.display(),
        gate.display(),
    );
    create(&mut b, "t", &["sh", "-c", &script], 80, 24);

    // Invalid `suspend` shapes must be refused with `bad_request`.
    let mut a_sub = sub_1_10("t", Mode::Raw, Role::Own, None);
    a_sub.flow = Some(Flow::Block);
    a_sub.transient = Some(true);
    let sa: SubscribeReply = a.request(Op::Subscribe(a_sub)).unwrap();
    let lease_tok = sa.lease.clone().expect("transient lease token");
    for bad in [
        Suspend { handle: None, all: None, suspended: true },
        Suspend { handle: None, all: Some(false), suspended: true },
        Suspend { handle: Some(sa.handle), all: Some(true), suspended: true },
    ] {
        assert_eq!(a.request::<Empty>(Op::Suspend(bad)).unwrap_err().code(), Some(code::BAD_REQUEST));
    }

    let mut seen_a = Seen::default();
    read_until(&mut a, &mut seen_a, 10, |s| contains(&s.bytes, b"READY"));

    let sb: SubscribeReply = b.request(Op::Subscribe(sub_1_10("t", Mode::Raw, Role::Attach, None))).unwrap();
    let mut seen_b = Seen::default();
    read_until(&mut b, &mut seen_b, 10, |s| contains(&s.bytes, b"READY"));

    // Trigger Stage 1 flood while `a` stops reading -> `t.flow` becomes `"blocked"`.
    gate_fd.write_all(b"1\n").unwrap();
    wait_status(&mut sf, |st| st.terminals.iter().any(|t| t.id == "t" && t.flow == "blocked"));

    // Suspend `a`: must unblock the PTY immediately (`flow == "live"`), demote to `Lossy`, keep `Own`.
    let _: Empty = a.request(Op::Suspend(Suspend { handle: Some(sa.handle), all: None, suspended: true })).unwrap();
    let _ = a.take_backlog(); // discard frames already in flight before the Suspend reply
    let st_after = b.request::<StatusReply>(Op::Status).unwrap().status;
    let t_st = st_after.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(t_st.flow, "live", "suspending blocked owner must unblock PTY immediately");
    let sub_a = t_st.subscribers.iter().find(|s| s.conn == a_conn).unwrap();
    assert!(sub_a.suspended);
    assert_eq!(sub_a.flow, Flow::Lossy);
    assert_eq!(sub_a.role, Role::Own);

    // Wait for `b` to finish receiving Stage 1 (proving PTY truly unblocked) then run Stage 2.
    read_until(&mut b, &mut seen_b, 15, |s| contains(&s.bytes, b"FLOOD1_DONE"));
    gate_fd.write_all(b"2\n").unwrap();
    read_until(&mut b, &mut seen_b, 10, |s| contains(&s.bytes, b"BURST2_DONE") && s.events.contains(&Event::Bell));
    // Change `last_writer` (`b` writes) and `a`'s own `viewport` while `a` is suspended.
    b.input(sb.handle, b"z").unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 99, rows: 33 })).unwrap();
    // Owner-thread ordering barrier on `a`: ZERO frames (no OUTPUT, REPAINT, bell, or EVENT state) while suspended!
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa.handle })).unwrap();
    let while_susp: Vec<_> = a.take_backlog().into_iter().filter(|f| f.stream == sa.handle).collect();
    assert!(while_susp.is_empty(), "suspended handle must receive 0 frames, got {} frame(s)", while_susp.len());

    // Unsuspend `a`: immediately restores `flow: Block`, delivers keep `EVENT state` strictly ahead
    // of fresh `REPAINT`, preserving `Own` + transient `lease` + updated `title`/`modes`/`last_writer`/`viewport`.
    let _: Empty = a.request(Op::Suspend(Suspend { handle: Some(sa.handle), all: None, suspended: false })).unwrap();
    let st_un = b.request::<StatusReply>(Op::Status).unwrap().status;
    let sub_a_un =
        st_un.terminals.iter().find(|t| t.id == "t").unwrap().subscribers.iter().find(|s| s.conn == a_conn).unwrap();
    assert!(!sub_a_un.suspended);
    assert_eq!(sub_a_un.flow, Flow::Block);
    assert_eq!(sub_a_un.role, Role::Own);

    let mut un_seen = Seen::default();
    for f in a.take_backlog() {
        if f.stream == sa.handle {
            un_seen.take(&f);
        }
    }
    assert!(un_seen.trace.len() >= 2, "expected state + repaint on unsuspend, got {:?}", un_seen.trace);
    assert_eq!(un_seen.trace[0], "state", "EVENT state must precede REPAINT on unsuspend: {:?}", un_seen.trace);
    assert!(un_seen.trace[1].starts_with("repaint@"), "REPAINT must follow unsuspend EVENT state: {:?}", un_seen.trace);
    assert!(!un_seen.events.iter().any(is_legacy_replaced), "legacy event on unsuspend: {:?}", un_seen.events);
    let un_st = match &un_seen.events[0] {
        Event::State(s) => s.as_ref(),
        other => panic!("expected unsuspend State, got {other:?}"),
    };
    assert!(!un_st.you.suspended);
    assert_eq!(un_st.you.role, Role::Own);
    assert!(un_st.you.transient);
    assert_eq!(un_st.you.lease.as_deref(), Some(lease_tok.as_str()));
    assert_eq!(un_st.you.viewport, Some(Size { cols: 99, rows: 33 }));
    assert_eq!(un_st.title, "while-susp");
    assert!(un_st.modes.bracketed_paste);
    assert_eq!(un_st.last_writer, Some(WriterInfo { conn: b_conn, client: "sibling-b".into() }));
    assert!(contains(&un_seen.bytes, b"BURST2_DONE"), "unsuspend REPAINT must show latest screen");

    // Stage 3 output after unsuspend continues seamlessly from the REPAINT seq with zero gaps.
    gate_fd.write_all(b"3\n").unwrap();
    read_until(&mut a, &mut un_seen, 10, |s| contains(&s.output, b"AFTER_UNSUSPEND"));
    assert!(un_seen.gaps.is_empty(), "gaps after unsuspend: {:?}", un_seen.gaps);
}

/// (1.10, feature `suspend`) Connection-wide `suspend { all: true }` is orthogonal to per-handle
/// suspend (`effective = handle_suspended || conn_suspended`), `subscribe { suspended: true,
/// state_events: true }` sends exactly one initial `EVENT state` (with `you.suspended: true`) and
/// no `REPAINT`, `prior_owner` reinstatement while suspended keeps `Lossy` + zero frames, and
/// `exit`/`closed` still deliver while suspended.
#[test]
fn suspend_all_orthogonal_subscribe_suspended_reinstatement_and_exit() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "wall-conn").unwrap();
    let mut peer = Client::connect(&d.socket, "peer").unwrap();
    for cli in [&mut c, &mut peer] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let c_conn = c.welcome.conn.expect("c conn");

    let mk_gate = |name: &str| {
        let p = d.dir.join(format!("{name}.fifo"));
        assert!(std::process::Command::new("mkfifo").arg(&p).status().unwrap().success());
        let fd = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        (p, fd)
    };
    let (g1, mut g1_fd) = mk_gate("g1");
    let (g2, mut g2_fd) = mk_gate("g2");
    let (g3, mut g3_fd) = mk_gate("g3");

    for (id, g) in [("t1", &g1), ("t2", &g2), ("t3", &g3)] {
        let sc = format!(
            "stty raw -echo; printf 'INIT_{id}\\r\\n'; read -r _ < '{}'; printf '\\033]2;t_{id}\\007UPD_{id}\\r\\n'; exec sleep 100",
            g.display()
        );
        create(&mut peer, id, &["sh", "-c", &sc], 80, 24);
    }

    // `t1`: normal durable owner; `t2`: subscribed with `suspended: true`.
    let mut req1 = sub_1_10("t1", Mode::Raw, Role::Own, None);
    req1.flow = Some(Flow::Block);
    let s1: SubscribeReply = c.request(Op::Subscribe(req1)).unwrap();
    let mut seen1 = Seen::default();
    read_until(&mut c, &mut seen1, 10, |s| contains(&s.bytes, b"INIT_t1"));

    let mut req2 = sub_1_10("t2", Mode::Raw, Role::Attach, None);
    req2.suspended = Some(true);
    let s2: SubscribeReply = c.request(Op::Subscribe(req2)).unwrap();
    let _: Empty = c.request(Op::Ping).unwrap();
    let s2_init: Vec<_> = c.take_backlog().into_iter().filter(|f| f.stream == s2.handle).collect();
    assert_eq!(s2_init.len(), 1, "subscribe(suspended: true) must send exactly 1 frame (initial EVENT state)");
    assert_eq!(s2_init[0].ty, ty::EVENT);
    match serde_json::from_slice::<Event>(&s2_init[0].payload).unwrap() {
        Event::State(st) => {
            assert!(st.you.suspended);
            assert!(st.created_at > 0);
            assert_eq!(st.ver, 1);
        }
        other => panic!("expected initial EVENT state, got {other:?}"),
    }

    // Connection-wide `suspend { all: true, suspended: true }`.
    let _: Empty = c.request(Op::Suspend(Suspend { handle: None, all: Some(true), suspended: true })).unwrap();

    // Subscribe to `t3` while `conn_suspended == true` (with `suspended: None`): inherits conn_suspended!
    let s3: SubscribeReply = c.request(Op::Subscribe(sub_1_10("t3", Mode::Raw, Role::Attach, None))).unwrap();
    let _: Empty = c.request(Op::Ping).unwrap();
    let s3_init: Vec<_> = c.take_backlog().into_iter().filter(|f| f.stream == s3.handle).collect();
    assert_eq!(s3_init.len(), 1, "subscribe under conn_suspended must send 1 initial EVENT state and no REPAINT");
    match serde_json::from_slice::<Event>(&s3_init[0].payload).unwrap() {
        Event::State(st) => assert!(st.you.suspended),
        other => panic!("expected initial EVENT state, got {other:?}"),
    }

    // While `c` is suspended on `t1` (durable owner), `peer` takes a transient lease on `t1` and
    // disconnects -> `c` is reinstated as `Role::Own` while STILL suspended and `Flow::Lossy`!
    let mut temp_lessee = Client::connect(&d.socket, "temp-lessee").unwrap();
    temp_lessee.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut tr = sub_1_10("t1", Mode::None, Role::Own, Some((60, 20)));
    tr.transient = Some(true);
    let _st: SubscribeReply = temp_lessee.request(Op::Subscribe(tr)).unwrap();
    drop(temp_lessee);
    // Wait via peer's `list` / `status` for `c` to be reinstated as owner on `t1`.
    let mut sf = Client::connect(&d.socket, "sf2").unwrap();
    sf.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(10) })).unwrap();
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| {
            t.id == "t1"
                && t.owner.as_ref().is_some_and(|o| o.conn == c_conn && !o.transient)
                && t.subscribers
                    .iter()
                    .any(|s| s.conn == c_conn && s.role == Role::Own && s.suspended && s.flow == Flow::Lossy)
        })
    });

    // Release output + title updates on all three terminals; observe via `peer` so we know they landed.
    let mut obs = Vec::new();
    for id in ["t1", "t2", "t3"] {
        let sr: SubscribeReply = peer.request(Op::Subscribe(sub_1_10(id, Mode::None, Role::Watch, None))).unwrap();
        obs.push((id, sr.handle));
    }
    let _ = peer.request::<Empty>(Op::Ping).unwrap();
    let _ = peer.take_backlog();
    g1_fd.write_all(b"go\n").unwrap();
    g2_fd.write_all(b"go\n").unwrap();
    g3_fd.write_all(b"go\n").unwrap();
    let mut titles_seen = std::collections::HashSet::new();
    let until = Instant::now() + Duration::from_secs(10);
    while titles_seen.len() < 3 {
        assert!(Instant::now() < until, "timed out waiting for t1..t3 updates, saw {titles_seen:?}");
        let f = peer.next_frame().unwrap();
        if f.ty == ty::EVENT
            && let Ok(Event::State(st)) = serde_json::from_slice::<Event>(&f.payload)
            && st.title.starts_with("t_t")
        {
            titles_seen.insert(st.title);
        }
    }

    // Zero frames on `c` across all three handles while connection-suspended!
    for h in [s1.handle, s2.handle, s3.handle] {
        let _: SyncReply = c.request(Op::Sync(HandleOnly { handle: h })).unwrap();
    }
    assert!(c.take_backlog().is_empty(), "expected 0 frames while conn_suspended");

    // Connection-wide unsuspend (`all: true, suspended: false`):
    // - `t1` and `t3` unsuspend (each gets `EVENT state` -> `REPAINT`, and `t1` restores `Flow::Block` + `Role::Own`).
    // - `t2` stays suspended because its per-handle `handle_suspended` is STILL true!
    let _: Empty = c.request(Op::Suspend(Suspend { handle: None, all: Some(true), suspended: false })).unwrap();
    let backlog = c.take_backlog();
    let frames_for = |h: u32| -> Vec<_> { backlog.iter().filter(|f| f.stream == h).collect() };
    assert!(frames_for(s2.handle).is_empty(), "individually suspended t2 must stay quiet across all:false");

    for (h, want_title, want_text, want_role) in
        [(s1.handle, "t_t1", b"UPD_t1".as_slice(), Role::Own), (s3.handle, "t_t3", b"UPD_t3".as_slice(), Role::Attach)]
    {
        let mut seen = Seen::default();
        for f in frames_for(h) {
            seen.take(f);
        }
        assert_eq!(seen.trace.first().map(String::as_str), Some("state"), "handle {h}: {:?}", seen.trace);
        assert!(seen.trace.get(1).is_some_and(|t| t.starts_with("repaint@")), "handle {h}: {:?}", seen.trace);
        let st = match &seen.events[0] {
            Event::State(s) => s.as_ref(),
            other => panic!("expected State, got {other:?}"),
        };
        assert!(!st.you.suspended);
        assert_eq!(st.you.role, want_role);
        assert_eq!(st.title, want_title);
        assert!(contains(&seen.bytes, want_text));
    }
    let st_now = peer.request::<StatusReply>(Op::Status).unwrap().status;
    let t1_sub =
        st_now.terminals.iter().find(|t| t.id == "t1").unwrap().subscribers.iter().find(|s| s.conn == c_conn).unwrap();
    assert!(!t1_sub.suspended && t1_sub.flow == Flow::Block && t1_sub.role == Role::Own);
    let t2_sub =
        st_now.terminals.iter().find(|t| t.id == "t2").unwrap().subscribers.iter().find(|s| s.conn == c_conn).unwrap();
    assert!(t2_sub.suspended);

    // Unsuspend `t2` per-handle -> now receives `EVENT state` -> `REPAINT`.
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(s2.handle), all: None, suspended: false })).unwrap();
    let mut seen2 = Seen::default();
    for f in c.take_backlog() {
        if f.stream == s2.handle {
            seen2.take(&f);
        }
    }
    assert_eq!(seen2.trace.first().map(String::as_str), Some("state"));
    assert!(seen2.trace.get(1).is_some_and(|t| t.starts_with("repaint@")));
    assert!(contains(&seen2.bytes, b"UPD_t2"));

    // Suspend `t1` again, then kill `t1`: suspended subscriber STILL gets `Exit(ver)` and `Closed(ver)`
    // (and NO routine `EVENT state(Exit)` while suspended).
    let _: Empty = c.request(Op::Suspend(Suspend { handle: Some(s1.handle), all: None, suspended: true })).unwrap();
    let _ = c.take_backlog();
    let _: Empty = peer.request(Op::Kill(Kill { id: "t1".into(), signal: Some("KILL".into()) })).unwrap();
    let mut end1 = Seen::default();
    read_until(&mut c, &mut end1, 10, |s| s.closed);
    assert!(
        !end1.events.iter().any(|e| matches!(e, Event::State(_))),
        "suspended handle must not get EVENT state(Exit), got {:?}",
        end1.events
    );
    assert_eq!(end1.events.len(), 2, "expected only Exit + Closed while suspended, got {:?}", end1.events);
    let exit_ver = match &end1.events[0] {
        Event::Exit { ver: Some(v), .. } => *v,
        other => panic!("expected Exit with ver, got {other:?}"),
    };
    assert_eq!(end1.events[1], Event::Closed { ver: Some(exit_ver) });
}
