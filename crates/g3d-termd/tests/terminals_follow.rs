//! Following the set of terminals (protocol 1.8; PROTOCOL.md "`terminals_follow`"): the set, then
//! `created`, `exited` and `closed` as they happen, the set and the events meeting exactly under
//! creates in a tight loop, the lag bound, a namespace's end, a follower that doesn't keep an empty
//! namespace, and following again after the engine restarts. Each test runs its own daemon on a
//! private socket.

mod common;
use common::*;
use g3d::{Client, ClientError, SetEvent};
use g3d_wire::frame::ty;
use g3d_wire::*;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

const SLEEPER: &[&str] = &["sh", "-c", "exec sleep 100"];

fn change(c: &mut Client) -> TerminalChange {
    match c.next_set_event() {
        Ok(SetEvent::Change(ch)) => ch,
        other => panic!("expected a terminal change, got {other:?}"),
    }
}

fn kill(c: &mut Client, id: &str) {
    let _: Empty = c.request(Op::Kill(Kill { id: id.into(), signal: None })).unwrap();
}

/// No set event reaches `c` for `ms`.
fn quiet(c: &mut Client, ms: u64) {
    c.set_read_timeout(Some(Duration::from_millis(ms))).unwrap();
    match c.next_set_event() {
        Err(ClientError::Io(e))
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
        other => panic!("expected nothing, got {other:?}"),
    }
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
}

#[test]
fn the_set_then_each_terminal_as_it_is_created() {
    let d = Daemon::start();
    let mut c = d.client();
    assert!(c.welcome.features.iter().any(|f| f == "terminals_follow"));
    assert_eq!(c.welcome.proto, [1, 8]);
    let t1 = create(&mut c, "t1", SLEEPER, 80, 24);
    let mut f = d.client();
    let set = f.terminals_follow().unwrap();
    assert_eq!(set.iter().map(|t| (t.id.as_str(), t.handle)).collect::<Vec<_>>(), [("t1", t1.handle)]);
    let listed: ListReply = c.request(Op::List).unwrap();
    assert_eq!(set, listed.terminals, "the set's entries are list's");

    let t2 = create(&mut c, "t2", SLEEPER, 100, 30);
    let TerminalChange::Created(info) = change(&mut f) else { panic!("not created") };
    assert_eq!((info.id.as_str(), info.handle, info.pid), ("t2", t2.handle, t2.pid));
    assert_eq!((info.cols, info.rows, info.seq), (100, 30, 0));
    assert_eq!(info.argv, t2.argv);
    assert_eq!(info.cwd, t2.cwd);
    assert!(info.created_at > 0);

    // A follower that creates hears `created` before its own `create` reply.
    let req = f
        .send_request(Op::Create(Create {
            id: "t3".into(),
            argv: Some(SLEEPER.iter().map(|s| s.to_string()).collect()),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    let mut order = Vec::new();
    while order.len() < 2 {
        let fr = f.next_frame().unwrap();
        match fr.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&fr.payload).unwrap() {
                Event::Terminal(TerminalChange::Created(t)) => order.push(format!("created {}", t.id)),
                ev => panic!("{ev:?}"),
            },
            ty::REPLY => {
                let head: ReplyHead = serde_json::from_slice(&fr.payload).unwrap();
                assert!(head.ok && head.req == req);
                order.push("reply".into());
            }
            other => panic!("frame {other:#x}"),
        }
    }
    assert_eq!(order, ["created t3", "reply"]);
    // A create that fails announces nothing.
    let bad = c.request::<CreateReply>(Op::Create(Create {
        id: "t4".into(),
        argv: Some(vec!["/nonexistent/program".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    }));
    assert_eq!(bad.unwrap_err().code(), Some(code::SPAWN_FAILED));
    quiet(&mut f, 300);
}

#[test]
fn a_program_that_exits_is_exited_then_closed() {
    let d = Daemon::start();
    let mut f = d.client();
    assert!(f.terminals_follow().unwrap().is_empty());
    let mut c = d.client();
    let t = create(&mut c, "t", &["sh", "-c", "sleep 0.3; exit 3"], 80, 24);
    assert!(matches!(change(&mut f), TerminalChange::Created(i) if i.id == "t"));
    match change(&mut f) {
        TerminalChange::Exited { id, handle, code, signal, .. } => {
            assert_eq!((id.as_str(), handle, code, signal), ("t", t.handle, Some(3), None));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(change(&mut f), TerminalChange::Closed { id: "t".into(), handle: t.handle });
    let listed: ListReply = c.request(Op::List).unwrap();
    assert!(listed.terminals.is_empty(), "a closed terminal is gone from list by the time it is told");
}

#[test]
fn kill_is_exited_then_closed() {
    let d = Daemon::start();
    let mut c = d.client();
    let t = create(&mut c, "t", &["sh", "-c", "echo hi; exec sleep 100"], 80, 24);
    let mut f = d.client();
    assert_eq!(f.terminals_follow().unwrap().len(), 1);
    std::thread::sleep(Duration::from_millis(200)); // its `hi` is read
    kill(&mut c, "t");
    match change(&mut f) {
        TerminalChange::Exited { id, signal, code, seq, .. } => {
            assert_eq!((id.as_str(), signal.as_deref(), code), ("t", Some("HUP"), None));
            assert!(seq >= 3, "seq is the end of its output: {seq}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(change(&mut f), TerminalChange::Closed { id: "t".into(), handle: t.handle });
    quiet(&mut f, 300);
}

#[test]
fn unfollow_stops_the_events_and_following_again_answers_a_fresh_set() {
    let d = Daemon::start();
    let mut c = d.client();
    let mut f = d.client();
    f.terminals_follow().unwrap();
    f.terminals_unfollow().unwrap();
    create(&mut c, "a", SLEEPER, 80, 24);
    quiet(&mut f, 300);
    let set = f.terminals_follow().unwrap();
    assert_eq!(set.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a"]);
    create(&mut c, "b", SLEEPER, 80, 24);
    assert!(matches!(change(&mut f), TerminalChange::Created(i) if i.id == "b"));
    // Again while following: the set, and a change sent before the reply isn't told twice.
    create(&mut c, "c", SLEEPER, 80, 24);
    std::thread::sleep(Duration::from_millis(100));
    let set = f.terminals_follow().unwrap();
    assert_eq!(set.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    quiet(&mut f, 300);
}

/// `stop`: every terminal ends (`exited`, `closed`), then the `namespace` event with the reason,
/// then the connection closes, with no `ERROR` `exiting`. A connection that also follows the
/// status document hears the event, then its last document.
#[test]
fn stop_is_each_terminal_closed_then_the_namespace_leaving() {
    let d = Daemon::start();
    let mut c = d.client();
    let a = create(&mut c, "a", SLEEPER, 80, 24);
    let b = create(&mut c, "b", SLEEPER, 80, 24);
    let mut f = d.client();
    assert_eq!(f.terminals_follow().unwrap().len(), 2);
    let mut both = d.client();
    both.terminals_follow().unwrap();
    let _: StatusFollowReply = both.request(Op::StatusFollow(StatusFollow::default())).unwrap();
    let _: Empty = c.request(Op::Stop).unwrap();
    let mut closed = HashSet::new();
    loop {
        match f.next_set_event().unwrap() {
            SetEvent::Change(TerminalChange::Exited { .. }) => {}
            SetEvent::Change(TerminalChange::Closed { handle, .. }) => assert!(closed.insert(handle)),
            SetEvent::Leaving { exit_reason } => {
                assert_eq!(exit_reason.as_deref(), Some(exit_reason::STOP));
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(closed, HashSet::from([a.handle, b.handle]));
    match f.next_frame() {
        Err(ClientError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof),
        other => panic!("expected the connection to close, got {other:?}"),
    }
    // Both kinds of following: the event, then the last document, then the end.
    let mut saw_event = false;
    loop {
        let fr = both.next_frame().unwrap();
        if fr.ty != ty::EVENT {
            continue;
        }
        match serde_json::from_slice::<Event>(&fr.payload).unwrap() {
            Event::Namespace { exiting: true, .. } => saw_event = true,
            Event::Status(doc) if doc.daemon.exiting => {
                assert!(saw_event, "the namespace event comes before the last document");
                break;
            }
            _ => {}
        }
    }
    assert!(both.next_frame().is_err());
}

/// A connection that only follows the set doesn't keep an empty namespace: the idle exit comes,
/// and the follower hears it.
#[test]
fn a_follower_does_not_keep_an_empty_namespace() {
    let d = Daemon::start_with(&["--idle-exit", "1"]);
    let mut f = d.client();
    assert!(f.terminals_follow().unwrap().is_empty());
    let _: Empty = f.request(Op::Ping).unwrap();
    let t0 = Instant::now();
    match f.next_set_event().unwrap() {
        SetEvent::Leaving { exit_reason } => assert_eq!(exit_reason.as_deref(), Some(exit_reason::IDLE)),
        other => panic!("{other:?}"),
    }
    assert!(t0.elapsed() < Duration::from_secs(5), "idle exit took {:?}", t0.elapsed());
    assert!(f.next_frame().is_err(), "the connection closes after the event");
}

/// The holder's `SIGTERM`: the terminal's end, then the namespace leaving, reason `sigterm`.
#[test]
fn sigterm_is_the_terminals_closed_then_the_namespace_leaving() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let t = create(&mut c, "t", SLEEPER, 80, 24);
    let mut f = d.client();
    f.terminals_follow().unwrap();
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        loop {
            match f.next_set_event() {
                Ok(SetEvent::Change(TerminalChange::Closed { handle, .. })) => seen.push(format!("closed {handle}")),
                Ok(SetEvent::Change(TerminalChange::Exited { handle, .. })) => seen.push(format!("exited {handle}")),
                Ok(SetEvent::Leaving { exit_reason }) => seen.push(format!("leaving {}", exit_reason.unwrap())),
                Ok(other) => seen.push(format!("{other:?}")),
                Err(_) => return seen,
            }
        }
    });
    d.stop();
    let h = t.handle;
    assert_eq!(reader.join().unwrap(), [format!("exited {h}"), format!("closed {h}"), "leaving sigterm".into()]);
}

/// A follower whose terminal events back up past `--terminals-follow-queue` hears
/// `terminals_lagged` and nothing more until it follows again. Its events back up here behind a
/// flood it watches on the same connection while it reads nothing.
#[test]
fn a_follower_past_the_bound_is_lagged_until_it_follows_again() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--terminals-follow-queue", "4096"]);
    let mut c = d.client();
    let flood = create(&mut c, "flood", &["yes", "flood-line-flood-line-flood-line"], 80, 24);
    let mut f = stalled_client(&d);
    f.terminals_follow().unwrap();
    subscribe(&mut f, "flood", Role::Watch, None);
    std::thread::sleep(Duration::from_millis(500)); // the socket fills; f reads nothing
    for i in 0..40 {
        create(&mut c, &format!("s{i}"), SLEEPER, 80, 24);
    }
    // Now read: some `created`, then `terminals_lagged`, then no terminal event.
    let mut created = 0;
    loop {
        let fr = f.next_frame().unwrap();
        match SetEvent::from_frame(&fr).unwrap() {
            Some(SetEvent::Change(TerminalChange::Created(_))) => created += 1,
            Some(SetEvent::Lagged) => break,
            Some(other) => panic!("{other:?}"),
            None => {}
        }
    }
    assert!(created < 40, "every event was queued: the bound did nothing");
    let _: Empty = f.request(Op::Unsubscribe(HandleOnly { handle: flood.handle })).unwrap();
    kill(&mut c, "s0");
    create(&mut c, "late", SLEEPER, 80, 24);
    // Frames of the flood already queued still come; no set event does.
    let until = Instant::now() + Duration::from_millis(800);
    f.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    while Instant::now() < until {
        match f.next_frame() {
            Ok(fr) => assert_eq!(SetEvent::from_frame(&fr).unwrap(), None, "a set event after terminals_lagged"),
            Err(ClientError::Io(_)) => {}
            Err(e) => panic!("{e}"),
        }
    }
    f.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let set = f.terminals_follow().unwrap();
    assert_eq!(set.len(), 41, "flood, s1..s39 and late");
    kill(&mut c, "late");
    assert!(matches!(change(&mut f), TerminalChange::Exited { id, .. } if id == "late"));
}

/// The bound counts what is still waiting, not what was ever sent: a follower that reads hears
/// many times the bound's worth of changes and never lags.
#[test]
fn a_follower_that_reads_never_lags_however_much_it_hears() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--terminals-follow-queue", "1024"]);
    let mut f = d.client();
    f.terminals_follow().unwrap();
    let socket = d.socket.clone();
    let creator = std::thread::spawn(move || {
        let mut c = Client::connect(&socket, "creator").unwrap();
        for i in 0..40 {
            create(&mut c, &format!("t{i}"), &["true"], 80, 24);
        }
    });
    let (mut bytes, mut closed) = (0usize, 0);
    while closed < 40 {
        let fr = f.next_frame().unwrap();
        bytes += fr.payload.len();
        match SetEvent::from_frame(&fr).unwrap() {
            Some(SetEvent::Change(TerminalChange::Closed { .. })) => closed += 1,
            Some(SetEvent::Change(_)) => {}
            other => panic!("{other:?}"),
        }
    }
    creator.join().unwrap();
    assert!(bytes > 8 * 1024, "only {bytes} B heard: not several times the bound");
}

/// A follower that creates nothing gets its reply first, then the changes, however busy the
/// namespace is as it follows.
#[test]
fn the_reply_comes_before_any_change() {
    let d = Daemon::start();
    let socket = d.socket.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let creator = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut c = Client::connect(&socket, "creator").unwrap();
            let mut i = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                create(&mut c, &format!("t{i}"), &["true"], 80, 24);
                i += 1;
            }
        })
    };
    for _ in 0..10 {
        let mut f = d.client();
        let req = f.send_request(Op::TerminalsFollow).unwrap();
        let first = f.next_frame().unwrap();
        assert_eq!(first.ty, ty::REPLY, "a frame before the reply: {:?}", String::from_utf8_lossy(&first.payload));
        let head: ReplyHead = serde_json::from_slice(&first.payload).unwrap();
        assert!(head.ok && head.req == req);
        assert!(SetEvent::from_frame(&f.next_frame().unwrap()).unwrap().is_some());
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    creator.join().unwrap();
}

/// An id used again as soon as its terminal is gone: a follower hears the old handle's `closed`
/// before the new handle's `created`, every time (a supervisor that respawns under the same name
/// keys on it).
#[test]
fn an_id_used_again_is_closed_before_it_is_created_again() {
    let d = Daemon::start();
    let mut f = d.client();
    f.terminals_follow().unwrap();
    let socket = d.socket.clone();
    let creator = std::thread::spawn(move || {
        let mut c = Client::connect(&socket, "creator").unwrap();
        let mut made = 0;
        while made < 30 {
            let r = c.request::<CreateReply>(Op::Create(Create {
                id: "x".into(),
                argv: Some(vec!["true".into()]),
                cols: 80,
                rows: 24,
                ..Default::default()
            }));
            match r {
                Ok(_) => made += 1,
                Err(e) if e.code() == Some(code::EXISTS) => {}
                Err(e) => panic!("{e}"),
            }
        }
    });
    let mut open: Option<u32> = None;
    let mut closes = 0;
    while closes < 30 {
        match change(&mut f) {
            TerminalChange::Created(t) => {
                assert_eq!(open, None, "x created again (handle {}) before handle {open:?} closed", t.handle);
                open = Some(t.handle);
            }
            TerminalChange::Exited { handle, .. } => assert_eq!(open, Some(handle)),
            TerminalChange::Closed { handle, .. } => {
                assert_eq!(open.take(), Some(handle));
                closes += 1;
            }
            other => panic!("{other:?}"),
        }
    }
    creator.join().unwrap();
}

/// The set and the events meet exactly: terminals created in a tight loop (half of them exit at
/// once) while followers join at different moments. Each follower knows each terminal exactly
/// once (in its set or by `created`), hears nothing of one before it knows it, and hears exactly
/// one `closed` for each it knew, by the namespace's end.
#[test]
fn the_set_and_the_events_meet_exactly_under_creates_in_a_tight_loop() {
    const N: usize = 80;
    let d = Daemon::start();
    let mut followers: Vec<(Client, Vec<TermInfo>)> = Vec::new();
    let socket = d.socket.clone();
    // How many followers had their set before each create was sent.
    let joined = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let creator = {
        let joined = joined.clone();
        std::thread::spawn(move || {
            let mut c = Client::connect(&socket, "creator").unwrap();
            let mut before = Vec::new();
            for i in 0..N {
                let argv: &[&str] = if i % 2 == 0 { SLEEPER } else { &["true"] };
                before.push(joined.load(std::sync::atomic::Ordering::SeqCst));
                create(&mut c, &format!("c{i}"), argv, 80, 24);
                let _ = tx.send(i);
            }
            before
        })
    };
    for at in [5, 30, 60] {
        while rx.recv().unwrap() < at {}
        let mut f = d.client();
        let set = f.terminals_follow().unwrap();
        joined.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        followers.push((f, set));
    }
    let before = creator.join().unwrap();
    let mut c = d.client();
    let _: Empty = c.request(Op::Stop).unwrap();
    for (k, (mut f, set)) in followers.into_iter().enumerate() {
        // handle → (id, closed)
        let mut known: BTreeMap<u32, (String, bool)> = BTreeMap::new();
        for t in &set {
            assert!(known.insert(t.handle, (t.id.clone(), false)).is_none());
        }
        loop {
            match f.next_set_event().unwrap() {
                SetEvent::Change(TerminalChange::Created(t)) => {
                    assert!(known.insert(t.handle, (t.id.clone(), false)).is_none(), "{} known twice", t.id);
                }
                SetEvent::Change(TerminalChange::Exited { handle, id, .. }) => {
                    assert!(known.contains_key(&handle), "{id} exited before it was known");
                }
                SetEvent::Change(TerminalChange::Closed { handle, id }) => {
                    let k = known.get_mut(&handle).unwrap_or_else(|| panic!("{id} closed before it was known"));
                    assert!(!k.1, "{id} closed twice");
                    k.1 = true;
                }
                SetEvent::Leaving { .. } => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(known.values().all(|(_, closed)| *closed), "a terminal it knew never closed: {known:?}");
        let ids: HashSet<&str> = known.values().map(|(id, _)| id.as_str()).collect();
        // Every terminal asked for after it had its set, and every sleeper (alive until the stop),
        // is known to it.
        for (i, b) in before.iter().enumerate() {
            let id = format!("c{i}");
            if *b > k || i % 2 == 0 {
                assert!(ids.contains(id.as_str()), "follower {k} never knew {id}");
            }
        }
    }
}

/// Following doesn't survive an engine restart (its connection doesn't); the terminals do. After
/// a crash and after an upgrade a follower reconnects, follows again, and its set has every
/// terminal with the handle it had; the events go on from there.
#[test]
fn after_a_crash_or_an_upgrade_a_follower_follows_again() {
    let d = Daemon::start();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let a = create(&mut c, "a", SLEEPER, 80, 24);
    let b = create(&mut c, "b", SLEEPER, 80, 24);
    let mut f = d.client();
    assert_eq!(f.terminals_follow().unwrap().len(), 2);
    let brain = c.welcome.pid.unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    match f.next_set_event() {
        Err(ClientError::Io(_)) => {}
        other => panic!("a crash is the connection's end, no event: {other:?}"),
    }
    let mut f = d.reconnect(&instance);
    let set = f.terminals_follow().unwrap();
    let handles: Vec<(&str, u32)> = set.iter().map(|t| (t.id.as_str(), t.handle)).collect();
    assert_eq!(handles, [("a", a.handle), ("b", b.handle)]);
    let mut c = d.reconnect(&instance);
    kill(&mut c, "a");
    assert!(matches!(change(&mut f), TerminalChange::Exited { handle, .. } if handle == a.handle));
    assert_eq!(change(&mut f), TerminalChange::Closed { id: "a".into(), handle: a.handle });

    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade::default())).unwrap();
    match f.next_set_event() {
        Err(e) => assert_eq!(e.code(), Some(code::RESTART), "{e}"),
        other => panic!("an upgrade is ERROR restart: {other:?}"),
    }
    let mut f = d.reconnect(&instance);
    let set = f.terminals_follow().unwrap();
    assert_eq!(set.iter().map(|t| (t.id.as_str(), t.handle)).collect::<Vec<_>>(), [("b", b.handle)]);
    let mut c = d.reconnect(&instance);
    create(&mut c, "c", SLEEPER, 80, 24);
    assert!(matches!(change(&mut f), TerminalChange::Created(t) if t.id == "c"));
}
