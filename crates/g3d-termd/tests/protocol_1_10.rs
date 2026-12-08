//! Integration tests for protocol 1.10 (`state_table` / `EVENT state`, `suspend`, close ring).
//! Every test is event-driven and sleep-free.

mod common;

use common::{Daemon, Seen, bin, contains, create, read_until, stalled_client, sub_req};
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
        last_created_at: None,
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

    // Reconnect to generation 2 using the bounded `reconnect_gen` helper.
    let mut a2 = reconnect_gen(&d.socket, "viewer-a2", gen1 + 1);
    let mut leg2 = Client::connect(&d.socket, "legacy-19-2").unwrap();
    leg2.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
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

fn sub_ended_err(c: &mut Client, id: &str, last_created_at: Option<u64>) -> WireError {
    let mut s = sub_1_10(id, Mode::None, Role::Watch, None);
    s.last_created_at = last_created_at;
    match c.request::<SubscribeReply>(Op::Subscribe(s)).unwrap_err() {
        ClientError::Wire(w) => w,
        other => panic!("expected WireError, got {other:?}"),
    }
}

fn wait_term_closed(tf: &mut Client, id: &str) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "timed out waiting for terminal {id:?} to close");
        let f = tf.next_frame().unwrap();
        if f.ty == ty::EVENT
            && f.stream == 0
            && let Ok(Event::Terminal(TerminalChange::Closed { id: cid, .. })) =
                serde_json::from_slice::<Event>(&f.payload)
            && cid == id
        {
            return;
        }
    }
}

fn reconnect_gen(sock: &std::path::Path, name: &str, want_gen: u64) -> Client {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "timed out waiting for generation {want_gen}");
        match Client::connect(sock, name) {
            Ok(c) if c.welcome.generation == Some(want_gen) => {
                c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
                return c;
            }
            Ok(_) | Err(_) => std::thread::yield_now(),
        }
    }
}

/// (1.10, A4) Bounded close ring keyed by `(id, created_at)` records both natural exits and kills,
/// distinguishes reused ids, omits `ended` when `last_created_at` is absent or mismatched, and
/// evicts oldest entries past `--ended-ring`.
#[test]
fn ended_ring_natural_exit_kill_id_reuse_and_eviction() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--ended-ring", "3"]);
    let mut c = Client::connect(&d.socket, "ring-client").unwrap();
    let mut tf = Client::connect(&d.socket, "ring-follow").unwrap();
    for cli in [&mut c, &mut tf] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: TerminalsFollowReply = tf.request(Op::TerminalsFollow).unwrap();

    // 1. Natural exit with code 42.
    create(&mut c, "t", &["sh", "-c", "exit 42"], 80, 24);
    let created_1 = {
        let mut got = None;
        let until = Instant::now() + Duration::from_secs(10);
        while got.is_none() {
            assert!(Instant::now() < until, "no created event for t@1");
            let f = tf.next_frame().unwrap();
            if f.ty == ty::EVENT
                && f.stream == 0
                && let Ok(Event::Terminal(TerminalChange::Created(ti))) = serde_json::from_slice::<Event>(&f.payload)
                && ti.id == "t"
            {
                got = Some(ti.created_at);
            }
        }
        got.unwrap()
    };
    assert!(created_1 > 0);
    wait_term_closed(&mut tf, "t");

    let e1 = sub_ended_err(&mut c, "t", Some(created_1));
    assert_eq!(e1.code, code::NO_TERMINAL);
    let info1 = *e1.ended.expect("exact (id, created_at) must return ended");
    assert!(info1.at_ms > 0);
    assert_eq!(info1.exit, Some(ExitStatus { code: Some(42), signal: None }));

    // Omitted or mismatched `last_created_at` returns plain `no_terminal` without `ended`.
    let e_omit = sub_ended_err(&mut c, "t", None);
    assert_eq!((e_omit.code.as_str(), e_omit.ended), (code::NO_TERMINAL, None));
    let e_wrong = sub_ended_err(&mut c, "t", Some(created_1 + 777));
    assert_eq!((e_wrong.code.as_str(), e_wrong.ended), (code::NO_TERMINAL, None));

    // 2. Reuse the exact same `id: "t"` and end it with `kill(KILL)`: monotonic `created_at` > created_1.
    create(&mut c, "t", &["sleep", "100"], 80, 24);
    let created_2 = c.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;
    assert!(created_2 > created_1, "reused id must get strictly greater created_at ({created_2} vs {created_1})");
    let _: Empty = c.request(Op::Kill(Kill { id: "t".into(), signal: Some("KILL".into()) })).unwrap();
    wait_term_closed(&mut tf, "t");

    let e2 = sub_ended_err(&mut c, "t", Some(created_2));
    assert_eq!(e2.code, code::NO_TERMINAL);
    let info2 = *e2.ended.expect("kill must be recorded in close ring");
    assert!(info2.at_ms >= info1.at_ms);
    assert_eq!(info2.exit, Some(ExitStatus { code: None, signal: Some("KILL".into()) }));
    // Earlier identity `(t, created_1)` still resolves to its own exit status (code 42), not t@2's!
    assert_eq!(sub_ended_err(&mut c, "t", Some(created_1)).ended.as_deref(), Some(&info1));

    // 3. Eviction with `--ended-ring 3`: add e3 (ring size 3), then e4 (evicts oldest t@1).
    let run_exit = |c: &mut Client, tf: &mut Client, id: &str, code_n: i32| -> u64 {
        create(c, id, &["sh", "-c", &format!("exit {code_n}")], 80, 24);
        let until = Instant::now() + Duration::from_secs(10);
        let mut created = None;
        let mut closed = false;
        while !(created.is_some() && closed) {
            assert!(Instant::now() < until, "timed out on {id}");
            let f = tf.next_frame().unwrap();
            if f.ty == ty::EVENT && f.stream == 0 {
                match serde_json::from_slice::<Event>(&f.payload) {
                    Ok(Event::Terminal(TerminalChange::Created(ti))) if ti.id == id => created = Some(ti.created_at),
                    Ok(Event::Terminal(TerminalChange::Closed { id: cid, .. })) if cid == id => closed = true,
                    _ => {}
                }
            }
        }
        created.unwrap()
    };
    let created_3 = run_exit(&mut c, &mut tf, "e3", 3);
    let created_4 = run_exit(&mut c, &mut tf, "e4", 4);

    assert_eq!(sub_ended_err(&mut c, "t", Some(created_1)).ended, None, "oldest entry must be evicted past ring cap 3");
    assert_eq!(sub_ended_err(&mut c, "t", Some(created_2)).ended.as_deref(), Some(&info2));
    assert_eq!(
        sub_ended_err(&mut c, "e3", Some(created_3)).ended.and_then(|e| e.exit),
        Some(ExitStatus { code: Some(3), signal: None })
    );
    assert_eq!(
        sub_ended_err(&mut c, "e4", Some(created_4)).ended.and_then(|e| e.exit),
        Some(ExitStatus { code: Some(4), signal: None })
    );
}

/// (1.10, A4) The holder-retained close ring survives brain crash (`SIGKILL`), brain-only
/// `g3d upgrade`, and `g3d upgrade --holder` (record format 1.1).
#[test]
fn ended_ring_survives_brain_crash_upgrade_and_holder_upgrade() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "30"]);
    let mut c = Client::connect(&d.socket, "ring-persist").unwrap();
    let mut tf = Client::connect(&d.socket, "ring-persist-tf").unwrap();
    for cli in [&mut c, &mut tf] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: TerminalsFollowReply = tf.request(Op::TerminalsFollow).unwrap();
    let gen1 = c.welcome.generation.unwrap();

    create(&mut c, "nat", &["sh", "-c", "exit 5"], 80, 24);
    let mut nat_created = None;
    let mut nat_closed = false;
    let until = Instant::now() + Duration::from_secs(10);
    while !(nat_created.is_some() && nat_closed) {
        assert!(Instant::now() < until);
        let f = tf.next_frame().unwrap();
        if f.ty == ty::EVENT && f.stream == 0 {
            match serde_json::from_slice::<Event>(&f.payload) {
                Ok(Event::Terminal(TerminalChange::Created(ti))) if ti.id == "nat" => nat_created = Some(ti.created_at),
                Ok(Event::Terminal(TerminalChange::Closed { id, .. })) if id == "nat" => nat_closed = true,
                _ => {}
            }
        }
    }
    let nat_created = nat_created.unwrap();

    create(&mut c, "kld", &["sleep", "100"], 80, 24);
    let kld_created = c.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;
    let _: Empty = c.request(Op::Kill(Kill { id: "kld".into(), signal: Some("TERM".into()) })).unwrap();
    wait_term_closed(&mut tf, "kld");

    let want_nat = sub_ended_err(&mut c, "nat", Some(nat_created)).ended.expect("nat ended");
    let want_kld = sub_ended_err(&mut c, "kld", Some(kld_created)).ended.expect("kld ended");
    assert_eq!(want_nat.exit, Some(ExitStatus { code: Some(5), signal: None }));
    assert_eq!(want_kld.exit, Some(ExitStatus { code: None, signal: Some("TERM".into()) }));

    // 1. Brain crash (`SIGKILL` brain pid, holder stays alive).
    let brain_pid = c.welcome.pid.expect("brain pid");
    drop(c);
    drop(tf);
    // SAFETY: killing our own scratch brain child process.
    unsafe { libc::kill(brain_pid as i32, libc::SIGKILL) };
    let mut c2 = reconnect_gen(&d.socket, "after-crash", gen1 + 1);
    assert_eq!(sub_ended_err(&mut c2, "nat", Some(nat_created)).ended, Some(want_nat.clone()));
    assert_eq!(sub_ended_err(&mut c2, "kld", Some(kld_created)).ended, Some(want_kld.clone()));

    // 2. Brain-only `upgrade` (without `--holder`).
    let _: UpgradeReply = c2.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    drop(c2);
    let mut c3 = reconnect_gen(&d.socket, "after-brain-upg", gen1 + 2);
    assert_eq!(sub_ended_err(&mut c3, "nat", Some(nat_created)).ended, Some(want_nat.clone()));
    assert_eq!(sub_ended_err(&mut c3, "kld", Some(kld_created)).ended, Some(want_kld.clone()));

    // 3. Holder upgrade (`upgrade --holder`, record format 1.1).
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let _: UpgradeReply =
        c3.request(Op::Upgrade(Upgrade { binary: Some(next.display().to_string()), holder: Some(true) })).unwrap();
    drop(c3);
    let mut c4 = reconnect_gen(&d.socket, "after-holder-upg", gen1 + 3);
    let st4 = c4.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st4.daemon.holder.upgrades, 1);
    assert_eq!(st4.daemon.holder.hold, g3d_hold::HOLD);
    assert_eq!(sub_ended_err(&mut c4, "nat", Some(nat_created)).ended, Some(want_nat));
    assert_eq!(sub_ended_err(&mut c4, "kld", Some(kld_created)).ended, Some(want_kld));
}

/// (1.10, Addition (1)) A terminal restored from a pre-1.10 holder record that lacks `created_at`
/// in `meta` is assigned a positive `created_at` at restore, persists it in the holder record
/// across subsequent upgrades, and works cleanly with both `last_created_at` and omitted
/// `last_created_at`.
#[cfg(feature = "test-hooks")]
#[test]
fn pre_1_10_missing_created_at_assigned_and_persisted_on_restore() {
    let d = Daemon::start_env(
        &["--idle-exit", "0", "--upgrade-deadline", "30"],
        &[("G3D_TERMD_TEST_STRIP_CREATED_AT_FILE", "strip-created-at")],
    );
    let strip_file = d.dir.join("strip-created-at");
    std::fs::write(&strip_file, "").unwrap();
    let mut c = Client::connect(&d.socket, "legacy-meta").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let gen1 = c.welcome.generation.unwrap();
    create(&mut c, "old", &["sleep", "100"], 80, 24);
    // Remove the strip gate so the resumed holder restores the pre-1.10 record without `created_at`
    // and assigns + persists one.
    std::fs::remove_file(&strip_file).unwrap();

    let next1 = d.dir.join("g3d-termd-r1");
    std::fs::copy(bin(), &next1).unwrap();
    let _: UpgradeReply =
        c.request(Op::Upgrade(Upgrade { binary: Some(next1.display().to_string()), holder: Some(true) })).unwrap();
    drop(c);

    let mut c2 = reconnect_gen(&d.socket, "after-r1", gen1 + 1);
    let s2: SubscribeReply = c2.request(Op::Subscribe(sub_1_10("old", Mode::None, Role::Watch, None))).unwrap();
    let init = drain_states(&mut c2, s2.handle);
    let assigned = init[0].created_at;
    assert!(assigned > 0, "restored pre-1.10 terminal must be assigned a positive created_at");

    // A second holder upgrade must preserve the exact same persisted `created_at`.
    let next2 = d.dir.join("g3d-termd-r2");
    std::fs::copy(bin(), &next2).unwrap();
    let _: UpgradeReply =
        c2.request(Op::Upgrade(Upgrade { binary: Some(next2.display().to_string()), holder: Some(true) })).unwrap();
    drop(c2);

    let mut c3 = reconnect_gen(&d.socket, "after-r2", gen1 + 2);
    let s3: SubscribeReply = c3.request(Op::Subscribe(sub_1_10("old", Mode::None, Role::Watch, None))).unwrap();
    let init3 = drain_states(&mut c3, s3.handle);
    assert_eq!(init3[0].created_at, assigned, "assigned created_at must persist in holder record across upgrades");
    let _: Empty = c3.request(Op::Unsubscribe(HandleOnly { handle: s3.handle })).unwrap();

    let mut tf = Client::connect(&d.socket, "tf-r2").unwrap();
    tf.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: TerminalsFollowReply = tf.request(Op::TerminalsFollow).unwrap();
    let _: Empty = c3.request(Op::Kill(Kill { id: "old".into(), signal: Some("KILL".into()) })).unwrap();
    wait_term_closed(&mut tf, "old");

    // Viewer with `assigned` gets `WireError.ended`; viewer that never saw `created_at` omits it
    // and gets plain `no_terminal`.
    assert_eq!(
        sub_ended_err(&mut c3, "old", Some(assigned)).ended.and_then(|e| e.exit),
        Some(ExitStatus { code: None, signal: Some("KILL".into()) })
    );
    assert_eq!(sub_ended_err(&mut c3, "old", None).ended, None);
}

/// (1.10, Addition (2)) Mixed-version brain-only `g3d upgrade` (without `--holder`) from a
/// simulated 1.9 / hold-2.3 holder works cleanly: terminals survive, 1.10 `EVENT state` and
/// `Op::Suspend` work, and closes under the upgraded 1.10 brain still populate `WireError.ended`
/// in the brain's ring (falling back to brain finish time when `exited` lacks `at_ms`).
#[cfg(feature = "test-hooks")]
#[test]
fn mixed_version_brain_only_upgrade_from_1_9_hold_2_3_holder() {
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--upgrade-deadline", "30"], |cmd, _| {
        cmd.env("G3D_TERMD_TEST_HOLD_2_3", "1");
    });
    let mut c = Client::connect(&d.socket, "mixed-1").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let gen1 = c.welcome.generation.unwrap();
    let st1 = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st1.daemon.holder.hold, [2, 3], "simulated 1.9 holder must speak hold [2, 3]");

    create(&mut c, "keep", &["sleep", "100"], 80, 24);
    let keep_created = c.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;

    // Brain-only upgrade (without `--holder`) onto the hold-2.3 holder.
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    drop(c);

    let mut c2 = reconnect_gen(&d.socket, "mixed-2", gen1 + 1);
    let st2 = c2.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st2.daemon.holder.hold, [2, 3]);
    assert_eq!(st2.daemon.holder.upgrades, 0);
    assert_eq!(c2.welcome.proto, PROTO);

    // Restored terminal speaks full 1.10 (`EVENT state` + `Op::Suspend`) on the hold-2.3 holder.
    let sk: SubscribeReply = c2.request(Op::Subscribe(sub_1_10("keep", Mode::Raw, Role::Attach, None))).unwrap();
    let init = drain_states(&mut c2, sk.handle);
    assert_eq!(init[0].created_at, keep_created);
    assert_eq!(init[0].ver, 1);
    let _: Empty = c2.request(Op::Suspend(Suspend { handle: Some(sk.handle), all: None, suspended: true })).unwrap();
    let _: Empty = c2.request(Op::Suspend(Suspend { handle: Some(sk.handle), all: None, suspended: false })).unwrap();
    let _: Empty = c2.request(Op::Unsubscribe(HandleOnly { handle: sk.handle })).unwrap();

    // Closing a terminal under the upgraded 1.10 brain still populates `WireError.ended` within
    // this brain (even though the hold-2.3 holder sends no `at_ms` on `exited`).
    let mut tf = Client::connect(&d.socket, "mixed-tf").unwrap();
    tf.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let _: TerminalsFollowReply = tf.request(Op::TerminalsFollow).unwrap();
    let _: Empty = c2.request(Op::Kill(Kill { id: "keep".into(), signal: Some("TERM".into()) })).unwrap();
    wait_term_closed(&mut tf, "keep");
    let ended = sub_ended_err(&mut c2, "keep", Some(keep_created)).ended.expect("brain ring records close");
    assert!(ended.at_ms > 0);
    assert_eq!(ended.exit, Some(ExitStatus { code: None, signal: Some("TERM".into()) }));
}

/// (1.10, M1 + L1) Under backpressure with a small `--lossy-queue`:
/// - M1: the initial `EVENT state` queued ahead of a large `history_rows` `REPAINT` must not
///   count toward the lossy overflow check, so the full scrollback is delivered with zero `lagged`.
/// - L1: the initial `EVENT state` is `Keep`, so an immediate `Op::Suspend { all: true }` queued
///   right after `subscribe` while the writer is backed up cannot drop the initial `EVENT state`.
#[test]
fn initial_state_is_keep_and_does_not_trip_lossy_on_large_history_repaint() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--lossy-queue", "4096", "--status-min-interval-ms", "25"]);
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    let mut sf = Client::connect(&d.socket, "sf").unwrap();
    let mut c = Client::connect(&d.socket, "viewer").unwrap();
    for cli in [&mut ctrl, &mut sf, &mut c] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: StatusFollowReply = sf.request(Op::StatusFollow(StatusFollow { interval_ms: Some(25) })).unwrap();

    // 1. Terminal `hist` with 300 lines of scrollback (~10 KiB repaint, well above --lossy-queue 4096).
    create(
        &mut ctrl,
        "hist",
        &[
            "sh",
            "-c",
            "i=1; while [ $i -le 300 ]; do printf 'HIST-LINE-%04d-xxxxxxxxxxxxxxxxxxxx\\r\\n' $i; i=$((i+1)); done; printf 'HIST-END\\r\\n'; exec cat",
        ],
        80,
        24,
    );
    let mut probe = Client::connect(&d.socket, "probe").unwrap();
    probe.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let sp: SubscribeReply = probe.request(sub_req("hist", Mode::Raw, Role::Watch, None, None)).unwrap();
    let mut seen_p = Seen::default();
    read_until(&mut probe, &mut seen_p, 10, |s| contains(&s.bytes, b"HIST-END"));
    let _: Empty = probe.request(Op::Unsubscribe(HandleOnly { handle: sp.handle })).unwrap();
    drop(probe);

    // 2. Terminal `sub_imm` for L1 (subscribe immediately followed by `suspend { all: true }`).
    create(&mut ctrl, "sub_imm", &["sh", "-c", "printf 'IMM-READY\\r\\n'; exec cat"], 80, 24);

    // 3. Terminal `flood` to park `c`'s writer task on a full kernel socket buffer so frames queued
    //    into `c`'s `ConnOut` remain in the queue while subsequent ops run on owner threads.
    let gate_path = d.dir.join("m1-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate_path).status().unwrap().success());
    let mut gate = std::fs::OpenOptions::new().read(true).write(true).open(&gate_path).unwrap();
    create(
        &mut ctrl,
        "flood",
        &[
            "sh",
            "-c",
            &format!(
                "read _ < {}; yes 'FLOOD-PADDING-LINE-0123456789abcdef0123456789abcdef' | head -n 20000; exec cat",
                gate_path.display()
            ),
        ],
        80,
        24,
    );
    let sflood: SubscribeReply = c.request(sub_req("flood", Mode::Raw, Role::Attach, Some(Flow::Lossy), None)).unwrap();
    // Drain flood's initial repaint before starting the flood so `c` stops reading right here.
    let _ = drain_events_for(&mut c, sflood.handle);
    let flood_handle = sflood.handle;
    gate.write_all(b"go\n").unwrap();

    // Wait event-driven via StatusFollow until `c`'s flood sub lags (writer parked on full sockbuf).
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| {
            t.id == "flood" && t.subscribers.iter().any(|s| s.client == "viewer" && (s.lagging || s.queued > 0))
        })
    });

    // Pipeline on `c` while `run_writer` is parked:
    // (a) M1: subscribe to `hist` with `state_events: true` and `history_rows: 300`.
    let mut hist_sub = sub_1_10("hist", Mode::Raw, Role::Attach, None);
    hist_sub.flow = Some(Flow::Lossy);
    hist_sub.history_rows = Some(300);
    let req_hist = c.send_request(Op::Subscribe(hist_sub)).unwrap();

    // Wait until `hist` is subscribed on `c` before sending `suspend { all: true }` so `hist`'s
    // REPAINT is already queued (and NOT dropped by our L1 test's suspend!).
    // Actually: test L1 on a separate connection `c_l1`? Even simpler: keep `hist` on `c` and
    // test `sub_imm` + `suspend { all: true }` AFTER we finish `hist` — or just unsubscribe `hist`
    // after reading it, wait no: keep `flood` paused/killed after draining `c`!
    // Even cleaner: check `hist` first while `c`'s writer is parked, wait on StatusFollow for
    // `hist` to appear in `c`'s subscribers (meaning `Subscribe("hist")` finished on `hist`'s owner
    // thread while `c`'s writer was parked!).
    let st_after_hist = wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| t.id == "hist" && t.subscribers.iter().any(|s| s.client == "viewer"))
    });
    let hist_handle = st_after_hist.terminals.iter().find(|t| t.id == "hist").unwrap().handle;

    // Kill `flood` so draining `c` terminates cleanly, then read all frames for `hist` up to a sync.
    let _: Empty = ctrl.request(Op::Kill(Kill { id: "flood".into(), signal: Some("KILL".into()) })).unwrap();
    let req_sync_hist = c.send_request(Op::Sync(HandleOnly { handle: hist_handle })).unwrap();

    let mut got_hist_reply = false;
    let mut hist_order: Vec<&'static str> = Vec::new();
    let mut hist_repaint_bytes = Vec::new();
    let mut got_hist_lagged = false;
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "timed out draining hist frames");
        let f = c.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(head.ok, "unexpected error reply: {:?}", String::from_utf8_lossy(&f.payload));
            if head.req == req_hist {
                got_hist_reply = true;
            } else if head.req == req_sync_hist {
                break;
            }
        } else if f.stream == hist_handle {
            match f.ty {
                ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                    Event::State(_) => hist_order.push("state"),
                    Event::Lagged { .. } => {
                        got_hist_lagged = true;
                        hist_order.push("lagged");
                    }
                    _ => {}
                },
                ty::REPAINT => {
                    hist_order.push("repaint");
                    let (_, vt) = g3d_wire::frame::parse_repaint(&f.payload).unwrap();
                    hist_repaint_bytes.extend_from_slice(vt);
                }
                _ => {}
            }
        }
    }
    assert!(got_hist_reply);
    assert!(
        !got_hist_lagged,
        "M1 violated: initial EVENT state tripped lossy lag on large history REPAINT ({hist_order:?})"
    );
    assert_eq!(hist_order, vec!["state", "repaint"], "expected initial state then repaint without lag");
    assert!(
        contains(&hist_repaint_bytes, b"HIST-LINE-0001") && contains(&hist_repaint_bytes, b"HIST-LINE-0300"),
        "M1 violated: history rows were silently dropped (repaint len {} B)",
        hist_repaint_bytes.len()
    );
    let _ = flood_handle;

    // 4. L1: subscribe to `sub_imm` and immediately pipeline `Op::Suspend { all: true }` while
    //    a fresh connection `c2`'s writer is parked on a full socket buffer; the initial
    //    `EVENT state` must be `Keep` and still arrive (never dropped by `drop_sub_frames`).
    let mut c2 = Client::connect(&d.socket, "viewer-l1").unwrap();
    c2.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let gate2_path = d.dir.join("l1-gate.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate2_path).status().unwrap().success());
    let mut gate2 = std::fs::OpenOptions::new().read(true).write(true).open(&gate2_path).unwrap();
    create(
        &mut ctrl,
        "flood2",
        &[
            "sh",
            "-c",
            &format!(
                "read _ < {}; yes 'FLOOD2-PADDING-LINE-0123456789abcdef0123456789abcdef' | head -n 20000; exec cat",
                gate2_path.display()
            ),
        ],
        80,
        24,
    );
    let sf2: SubscribeReply = c2.request(sub_req("flood2", Mode::Raw, Role::Attach, Some(Flow::Lossy), None)).unwrap();
    let _ = drain_events_for(&mut c2, sf2.handle);
    gate2.write_all(b"go\n").unwrap();
    wait_status(&mut sf, |st| {
        st.terminals.iter().any(|t| {
            t.id == "flood2" && t.subscribers.iter().any(|s| s.client == "viewer-l1" && (s.lagging || s.queued > 0))
        })
    });

    let req_imm = c2.send_request(Op::Subscribe(sub_1_10("sub_imm", Mode::Raw, Role::Attach, None))).unwrap();
    let req_susp = c2.send_request(Op::Suspend(Suspend { handle: None, all: Some(true), suspended: true })).unwrap();

    // Wait via StatusFollow until `sub_imm` is subscribed AND suspended on `c2` while `c2`'s writer
    // is still parked!
    let st_l1 = wait_status(&mut sf, |st| {
        st.terminals
            .iter()
            .any(|t| t.id == "sub_imm" && t.subscribers.iter().any(|s| s.client == "viewer-l1" && s.suspended))
    });
    let imm_handle = st_l1.terminals.iter().find(|t| t.id == "sub_imm").unwrap().handle;

    let _: Empty = ctrl.request(Op::Kill(Kill { id: "flood2".into(), signal: Some("KILL".into()) })).unwrap();
    let req_sync_imm = c2.send_request(Op::Sync(HandleOnly { handle: imm_handle })).unwrap();

    let mut imm_states = Vec::new();
    let mut imm_repaints = 0usize;
    let mut got_imm_reply = false;
    let mut got_susp_reply = false;
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "timed out draining sub_imm frames");
        let f = c2.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(head.ok, "unexpected error reply: {:?}", String::from_utf8_lossy(&f.payload));
            if head.req == req_imm {
                got_imm_reply = true;
            } else if head.req == req_susp {
                got_susp_reply = true;
            } else if head.req == req_sync_imm {
                break;
            }
        } else if f.stream == imm_handle {
            match f.ty {
                ty::EVENT => {
                    if let Event::State(s) = serde_json::from_slice::<Event>(&f.payload).unwrap() {
                        imm_states.push(*s);
                    }
                }
                ty::REPAINT => imm_repaints += 1,
                _ => {}
            }
        }
    }
    assert!(got_imm_reply && got_susp_reply);
    assert_eq!(
        imm_states.len(),
        1,
        "L1 violated: initial EVENT state was dropped by immediate suspend under backpressure (got {imm_states:?})"
    );
    assert_eq!(imm_repaints, 0, "immediate suspend under backpressure should drop queued REPAINT");
}

/// (1.10, L2 + M1 on unsuspend) `history_rows` requested via `subscribe { suspended: true,
/// history_rows }` or via `repaint { history_rows }` while suspended is remembered as the largest
/// pending count, applied to the live `REPAINT` on unsuspend (even under a small `--lossy-queue`
/// with zero `lagged`), and cleared afterward.
#[test]
fn suspend_preserves_pending_history_rows_and_clears_after_unsuspend() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--lossy-queue", "4096"]);
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    let mut a = Client::connect(&d.socket, "sub-a").unwrap();
    let mut b = Client::connect(&d.socket, "sub-b").unwrap();
    for cli in [&mut ctrl, &mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    create(
        &mut ctrl,
        "hist",
        &[
            "sh",
            "-c",
            "i=1; while [ $i -le 300 ]; do printf 'SUSP-HIST-%04d-xxxxxxxxxxxxxxxxxxxx\\r\\n' $i; i=$((i+1)); done; printf 'SUSP-HIST-END\\r\\n'; exec cat",
        ],
        80,
        24,
    );
    let mut probe = Client::connect(&d.socket, "probe").unwrap();
    probe.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let sp: SubscribeReply = probe.request(sub_req("hist", Mode::Raw, Role::Watch, None, None)).unwrap();
    let mut seen_p = Seen::default();
    read_until(&mut probe, &mut seen_p, 10, |s| contains(&s.bytes, b"SUSP-HIST-END"));
    let _: Empty = probe.request(Op::Unsubscribe(HandleOnly { handle: sp.handle })).unwrap();
    drop(probe);

    let read_unsuspend_repaint = |cli: &mut Client, handle: u32| -> (Vec<&'static str>, Vec<u8>) {
        let _: Empty = cli.request(Op::Suspend(Suspend { handle: Some(handle), all: None, suspended: false })).unwrap();
        let _: SyncReply = cli.request(Op::Sync(HandleOnly { handle })).unwrap();
        let mut order = Vec::new();
        let mut vt = Vec::new();
        for f in cli.take_backlog() {
            if f.stream != handle {
                continue;
            }
            match f.ty {
                ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                    Event::State(s) => {
                        assert!(!s.you.suspended);
                        order.push("state");
                    }
                    Event::Lagged { .. } => order.push("lagged"),
                    _ => {}
                },
                ty::REPAINT => {
                    order.push("repaint");
                    let (_, bytes) = g3d_wire::frame::parse_repaint(&f.payload).unwrap();
                    vt.extend_from_slice(bytes);
                }
                _ => {}
            }
        }
        (order, vt)
    };

    // Case A: `subscribe { suspended: true, history_rows: 300 }` -> unsuspend delivers history,
    // second suspend/unsuspend clears it (history 0).
    let mut sub_a = sub_1_10("hist", Mode::Raw, Role::Attach, None);
    sub_a.flow = Some(Flow::Lossy);
    sub_a.suspended = Some(true);
    sub_a.history_rows = Some(300);
    let sa: SubscribeReply = a.request(Op::Subscribe(sub_a)).unwrap();
    let _: SyncReply = a.request(Op::Sync(HandleOnly { handle: sa.handle })).unwrap();
    let init_a = a.take_backlog();
    assert!(!init_a.iter().any(|f| f.stream == sa.handle && f.ty == ty::REPAINT), "suspended subscribe sent REPAINT");
    assert_eq!(init_a.iter().filter(|f| f.stream == sa.handle && f.ty == ty::EVENT).count(), 1);

    let (order1, vt1) = read_unsuspend_repaint(&mut a, sa.handle);
    assert_eq!(order1, vec!["state", "repaint"], "unsuspend with large history must not lag");
    assert!(
        contains(&vt1, b"SUSP-HIST-0001") && contains(&vt1, b"SUSP-HIST-0300"),
        "unsuspend REPAINT lost subscribe history_rows (len {} B)",
        vt1.len()
    );

    // Suspend again and unsuspend with no new history request -> cleared to 0.
    let _: Empty = a.request(Op::Suspend(Suspend { handle: Some(sa.handle), all: None, suspended: true })).unwrap();
    let (order2, vt2) = read_unsuspend_repaint(&mut a, sa.handle);
    assert_eq!(order2, vec!["state", "repaint"]);
    assert!(
        !contains(&vt2, b"SUSP-HIST-0001"),
        "pending_history_rows must be cleared after unsuspend (got {} B)",
        vt2.len()
    );

    // Case B: `subscribe { suspended: true, history_rows: 0 }`, then `repaint(300)` and
    // `repaint(10)` while suspended -> remembers max (300), delivers on unsuspend, clears after.
    let mut sub_b = sub_1_10("hist", Mode::Raw, Role::Attach, None);
    sub_b.flow = Some(Flow::Lossy);
    sub_b.suspended = Some(true);
    let sb: SubscribeReply = b.request(Op::Subscribe(sub_b)).unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let _ = b.take_backlog();

    let _: Empty = b.request(Op::Repaint(RepaintOp { handle: sb.handle, history_rows: Some(300) })).unwrap();
    let _: Empty = b.request(Op::Repaint(RepaintOp { handle: sb.handle, history_rows: Some(10) })).unwrap();
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    assert!(
        !b.take_backlog().iter().any(|f| f.stream == sb.handle && f.ty == ty::REPAINT),
        "repaint while suspended must stay deferred until unsuspend"
    );

    let (order_b1, vt_b1) = read_unsuspend_repaint(&mut b, sb.handle);
    assert_eq!(order_b1, vec!["state", "repaint"]);
    assert!(
        contains(&vt_b1, b"SUSP-HIST-0001") && contains(&vt_b1, b"SUSP-HIST-0300"),
        "unsuspend REPAINT must apply largest pending repaint history_rows (len {} B)",
        vt_b1.len()
    );

    let _: Empty = b.request(Op::Suspend(Suspend { handle: Some(sb.handle), all: None, suspended: true })).unwrap();
    let (order_b2, vt_b2) = read_unsuspend_repaint(&mut b, sb.handle);
    assert_eq!(order_b2, vec!["state", "repaint"]);
    assert!(!contains(&vt_b2, b"SUSP-HIST-0001"), "pending_history_rows must clear after unsuspend");
}

/// (1.10, L4) `SubscribeReply.created_at` is returned for both `state_events: true` and legacy
/// subscribers, so a viewer without `state_events` can detect when an `id` was recreated with a
/// newer `created_at` while `subscribe` still succeeds and `WireError.ended` applies only on
/// `no_terminal`.
#[test]
fn subscribe_reply_reports_created_at_even_without_state_events() {
    let d = Daemon::start_with(&["--idle-exit", "0"]);
    let mut c = Client::connect(&d.socket, "c").unwrap();
    let mut tf = Client::connect(&d.socket, "tf").unwrap();
    for cli in [&mut c, &mut tf] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    let _: TerminalsFollowReply = tf.request(Op::TerminalsFollow).unwrap();

    create(&mut c, "reused", &["sleep", "100"], 80, 24);
    let created_1 = c.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;
    assert!(created_1 > 0);

    // Legacy (non-state_events) subscribe receives `created_at == Some(created_1)`.
    let s1: SubscribeReply = c.request(sub_req("reused", Mode::None, Role::Watch, None, None)).unwrap();
    assert_eq!(s1.created_at, Some(created_1));
    let _: Empty = c.request(Op::Unsubscribe(HandleOnly { handle: s1.handle })).unwrap();

    // Kill `reused` and recreate with the same id.
    let _: Empty = c.request(Op::Kill(Kill { id: "reused".into(), signal: Some("KILL".into()) })).unwrap();
    wait_term_closed(&mut tf, "reused");

    create(&mut c, "reused", &["sleep", "100"], 80, 24);
    let created_2 = c.request::<ListReply>(Op::List).unwrap().terminals[0].created_at;
    assert!(created_2 > created_1);

    // Subscribing with `last_created_at: Some(created_1)` and `state_events: None` succeeds
    // (live terminal), returning `created_at: Some(created_2)` so the client detects replacement.
    let s2: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "reused".into(),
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
            last_created_at: Some(created_1),
        }))
        .unwrap();
    assert_eq!(s2.created_at, Some(created_2));
    assert_ne!(s2.created_at, Some(created_1));
}

/// (1.10, test gap) `Op::Resize` emits `EVENT state` -> `REPAINT` (when scrollback is pulled) ->
/// `REPLY` in exact wire order for the resizing owner, and `EVENT state` -> `REPAINT` for siblings,
/// with zero legacy `Event::Size`.
#[test]
fn resize_op_orders_state_then_repaint_then_reply() {
    let d = Daemon::start_with(&["--idle-exit", "0"]);
    let mut a = Client::connect(&d.socket, "owner-a").unwrap();
    let mut b = Client::connect(&d.socket, "viewer-b").unwrap();
    for cli in [&mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    create(
        &mut a,
        "rz",
        &[
            "sh",
            "-c",
            "i=1; while [ $i -le 60 ]; do printf 'RZ-LINE-%02d\\r\\n' $i; i=$((i+1)); done; printf 'RZ-READY\\r\\n'; exec cat",
        ],
        80,
        24,
    );
    let sa: SubscribeReply = a.request(Op::Subscribe(sub_1_10("rz", Mode::Raw, Role::Own, None))).unwrap();
    let mut seen_a = Seen::default();
    read_until(&mut a, &mut seen_a, 10, |s| contains(&s.bytes, b"RZ-READY"));
    let _ = drain_events_for(&mut a, sa.handle);

    let sb: SubscribeReply = b.request(Op::Subscribe(sub_1_10("rz", Mode::Raw, Role::Attach, None))).unwrap();
    let _ = drain_events_for(&mut b, sb.handle);

    // Grow rows from 24 to 34 so scrollback is pulled onto the primary screen -> triggers REPAINT.
    let req_id = a.send_request(Op::Resize(Resize { handle: sa.handle, cols: 80, rows: 34 })).unwrap();
    let mut a_order: Vec<&'static str> = Vec::new();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < until, "timed out waiting for resize reply");
        let f = a.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let head: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(head.ok && head.req == req_id, "unexpected reply: {:?}", String::from_utf8_lossy(&f.payload));
            a_order.push("reply");
            break;
        } else if f.stream == sa.handle {
            match f.ty {
                ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                    Event::State(s) => {
                        assert_eq!((s.cols, s.rows), (80, 34));
                        a_order.push("state");
                    }
                    other if is_legacy_replaced(&other) => panic!("unexpected legacy event on resize: {other:?}"),
                    _ => {}
                },
                ty::REPAINT => {
                    let (head, _) = g3d_wire::frame::parse_repaint(&f.payload).unwrap();
                    assert_eq!((head.cols, head.rows), (80, 34));
                    a_order.push("repaint");
                }
                _ => {}
            }
        }
    }
    assert_eq!(a_order, vec!["state", "repaint", "reply"], "resize must emit EVENT state -> REPAINT -> REPLY");

    // Sibling `b` also sees `EVENT state` strictly ahead of `REPAINT` and zero legacy `Size`.
    let _: SyncReply = b.request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let mut b_order: Vec<&'static str> = Vec::new();
    for f in b.take_backlog() {
        if f.stream != sb.handle {
            continue;
        }
        match f.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::State(s) => {
                    assert_eq!((s.cols, s.rows), (80, 34));
                    b_order.push("state");
                }
                other if is_legacy_replaced(&other) => panic!("sibling got legacy event on resize: {other:?}"),
                _ => {}
            },
            ty::REPAINT => {
                let (head, _) = g3d_wire::frame::parse_repaint(&f.payload).unwrap();
                assert_eq!((head.cols, head.rows), (80, 34));
                b_order.push("repaint");
            }
            _ => {}
        }
    }
    assert_eq!(b_order, vec!["state", "repaint"]);
}

/// (1.10, test gap) Legacy (non-`state_events`) subscribers using `Op::Suspend`:
/// - While suspended under flood + title/pwd/modes changes: zero frames, no PTY pause, role kept.
/// - On unsuspend: `mode: Raw` gets `REPAINT` (with pending `history_rows`) -> `EVENT role` ->
///   legacy state events (`modes`, `title`, `pwd`, `owner`, `writer`) and zero `EVENT state`;
///   `mode: None` gets `EVENT size` -> `EVENT role` -> legacy state events and zero `REPAINT`/`state`.
#[test]
fn legacy_subscriber_suspend_and_unsuspend_sequence() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--block-high",
        "4096",
        "--block-low",
        "1024",
        "--status-min-interval-ms",
        "25",
    ]);
    let mut raw = Client::connect(&d.socket, "legacy-raw").unwrap();
    let mut none = Client::connect(&d.socket, "legacy-none").unwrap();
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    for cli in [&mut raw, &mut none, &mut ctrl] {
        cli.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }

    let gate_path = d.dir.join("legacy-susp.fifo");
    assert!(std::process::Command::new("mkfifo").arg(&gate_path).status().unwrap().success());
    let mut gate = std::fs::OpenOptions::new().read(true).write(true).open(&gate_path).unwrap();
    create(
        &mut ctrl,
        "leg",
        &[
            "sh",
            "-c",
            &format!(
                "i=1; while [ $i -le 120 ]; do printf 'LEG-HIST-%03d\\r\\n' $i; i=$((i+1)); done; \
                 printf 'LEG-INIT\\r\\n'; \
                 read _ < {}; \
                 printf '\\033]2;leg-title\\007\\033]7;file://host/leg\\007\\033[?2004h\\007'; \
                 yes 'LEG-FLOOD-0123456789abcdef0123456789abcdef' | head -n 4000; \
                 printf 'LEG-AFTER\\r\\n'; exec cat",
                gate_path.display()
            ),
        ],
        80,
        24,
    );

    let sraw: SubscribeReply = raw.request(sub_req("leg", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    let mut seen_raw = Seen::default();
    read_until(&mut raw, &mut seen_raw, 10, |s| contains(&s.bytes, b"LEG-INIT"));
    let _ = drain_events_for(&mut raw, sraw.handle);

    let snone: SubscribeReply = none.request(sub_req("leg", Mode::None, Role::Attach, None, None)).unwrap();
    let _ = drain_events_for(&mut none, snone.handle);

    // Suspend both legacy subscribers; request `repaint(120)` on `raw` while suspended.
    let _: Empty = raw.request(Op::Suspend(Suspend { handle: Some(sraw.handle), all: None, suspended: true })).unwrap();
    let _: Empty =
        none.request(Op::Suspend(Suspend { handle: Some(snone.handle), all: None, suspended: true })).unwrap();
    let _: Empty = raw.request(Op::Repaint(RepaintOp { handle: sraw.handle, history_rows: Some(120) })).unwrap();

    // Run flood + title + pwd + modes + bell while both legacy subs are suspended.
    let sc: SubscribeReply = ctrl.request(sub_req("leg", Mode::Raw, Role::Watch, Some(Flow::Lossy), None)).unwrap();
    gate.write_all(b"go\n").unwrap();
    let mut seen_c = Seen::default();
    read_until(&mut ctrl, &mut seen_c, 15, |s| contains(&s.bytes, b"LEG-AFTER"));
    let _: Empty = ctrl.request(Op::Unsubscribe(HandleOnly { handle: sc.handle })).unwrap();

    // Status confirms `legacy-raw` kept `Role::Own`, stayed suspended, and PTY is live (never paused).
    let st = ctrl.request::<StatusReply>(Op::Status).unwrap().status;
    let ti = st.terminals.iter().find(|t| t.id == "leg").unwrap();
    assert_eq!(ti.flow, "live");
    let sr_st = ti.subscribers.iter().find(|s| s.client == "legacy-raw").unwrap();
    assert_eq!(sr_st.role, Role::Own);
    assert!(sr_st.suspended);

    // Neither suspended legacy subscriber received any frames during the flood.
    let _: SyncReply = raw.request(Op::Sync(HandleOnly { handle: sraw.handle })).unwrap();
    assert!(
        !raw.take_backlog().iter().any(|f| f.stream == sraw.handle),
        "suspended legacy raw sub must receive 0 frames"
    );
    let _: SyncReply = none.request(Op::Sync(HandleOnly { handle: snone.handle })).unwrap();
    assert!(
        !none.take_backlog().iter().any(|f| f.stream == snone.handle),
        "suspended legacy none sub must receive 0 frames"
    );

    // Unsuspend `raw`: REPAINT (with requested history) -> Role(Own) -> Modes -> Title -> Pwd -> Owner -> Writer,
    // and ZERO `Event::State`.
    let _: Empty =
        raw.request(Op::Suspend(Suspend { handle: Some(sraw.handle), all: None, suspended: false })).unwrap();
    let _: SyncReply = raw.request(Op::Sync(HandleOnly { handle: sraw.handle })).unwrap();
    let mut raw_kinds = Vec::new();
    let mut raw_vt = Vec::new();
    for f in raw.take_backlog() {
        if f.stream != sraw.handle {
            continue;
        }
        match f.ty {
            ty::REPAINT => {
                raw_kinds.push("repaint");
                let (_, vt) = g3d_wire::frame::parse_repaint(&f.payload).unwrap();
                raw_vt.extend_from_slice(vt);
            }
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Role { role: Role::Own, reason: None } => raw_kinds.push("role"),
                Event::Modes(m) => {
                    assert!(m.bracketed_paste);
                    raw_kinds.push("modes");
                }
                Event::Title { title } => {
                    assert_eq!(title, "leg-title");
                    raw_kinds.push("title");
                }
                Event::Pwd { pwd } => {
                    assert_eq!(pwd, "file://host/leg");
                    raw_kinds.push("pwd");
                }
                Event::Owner { owner: Some(_), .. } => raw_kinds.push("owner"),
                Event::Writer { .. } => raw_kinds.push("writer"),
                Event::State(_) => panic!("legacy subscriber must never receive EVENT state"),
                other => panic!("unexpected legacy unsuspend event: {other:?}"),
            },
            other => panic!("unexpected frame ty {other:#x} on legacy unsuspend"),
        }
    }
    assert_eq!(raw_kinds, vec!["repaint", "role", "modes", "title", "pwd", "owner", "writer"]);
    assert!(
        contains(&raw_vt, b"LEG-AFTER") && contains(&raw_vt, b"LEG-FLOOD"),
        "unsuspend repaint missing screen/history"
    );

    // Unsuspend `none` (`Mode::None`): Size -> Role(Attach) -> Modes -> Title -> Pwd -> Owner -> Writer,
    // and ZERO `REPAINT` / `Event::State`.
    let _: Empty =
        none.request(Op::Suspend(Suspend { handle: Some(snone.handle), all: None, suspended: false })).unwrap();
    let _: SyncReply = none.request(Op::Sync(HandleOnly { handle: snone.handle })).unwrap();
    let mut none_kinds = Vec::new();
    for f in none.take_backlog() {
        if f.stream != snone.handle {
            continue;
        }
        match f.ty {
            ty::REPAINT => panic!("Mode::None subscriber must not receive REPAINT"),
            ty::EVENT => match serde_json::from_slice::<Event>(&f.payload).unwrap() {
                Event::Size { cols: 80, rows: 24, .. } => none_kinds.push("size"),
                Event::Role { role: Role::Attach, reason: None } => none_kinds.push("role"),
                Event::Modes(_) => none_kinds.push("modes"),
                Event::Title { .. } => none_kinds.push("title"),
                Event::Pwd { .. } => none_kinds.push("pwd"),
                Event::Owner { .. } => none_kinds.push("owner"),
                Event::Writer { .. } => none_kinds.push("writer"),
                Event::State(_) => panic!("legacy Mode::None subscriber must never receive EVENT state"),
                other => panic!("unexpected legacy Mode::None unsuspend event: {other:?}"),
            },
            other => panic!("unexpected frame ty {other:#x} on legacy Mode::None unsuspend"),
        }
    }
    assert_eq!(none_kinds, vec!["size", "role", "modes", "title", "pwd", "owner", "writer"]);
}
