//! The status document (PROTOCOL.md "`status`", "`status_follow`"; DESIGN.md "Status"): its shape
//! against a golden file of keys and types, its throttling (on change, no sooner than the interval,
//! a keepalive when quiet, every interval while output flows, a rate crossing zero), the last
//! document before an empty namespace leaves, and what a brain restart and an upgrade leave in it.
//! Each test runs its own daemon on a private socket.

mod common;
use common::*;
use g3d::Client;
use g3d_wire::frame::ty;
use g3d_wire::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A JSON value's shape: objects keep their keys, arrays their first element's shape, scalars
/// become their type's name.
fn shape(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
        Value::Array(a) => Value::Array(a.first().map(shape).into_iter().collect()),
        Value::String(_) => json!("string"),
        Value::Bool(_) => json!("bool"),
        Value::Number(n) if n.is_u64() || n.is_i64() => json!("int"),
        Value::Number(_) => json!("float"),
        Value::Null => json!("null"),
    }
}

/// Sets `c`'s read timeout. macOS refuses that (`EINVAL`) once the daemon has closed its end, as it
/// does right after its last status; what it sent is then there to read, up to the end.
fn read_timeout(c: &Client, t: Duration) {
    if let Err(e) = c.set_read_timeout(Some(t)) {
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
    }
}

/// The next status event on `c`, with the time it arrived (within 20 s: its own read timeout, not
/// the sliver a previous [`statuses_for`] left on the socket).
fn next_status(c: &mut Client) -> (Instant, Status) {
    read_timeout(c, Duration::from_secs(20));
    loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::EVENT
            && f.stream == 0
            && let Event::Status(doc) = serde_json::from_slice::<Event>(&f.payload).unwrap()
        {
            return (Instant::now(), *doc);
        }
    }
}

/// Status events on `c` for `secs` (the read timeout bounds the wait).
fn statuses_for(c: &mut Client, secs: f64) -> Vec<(Instant, Status)> {
    let until = Instant::now() + Duration::from_secs_f64(secs);
    let mut out = Vec::new();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return out;
        }
        read_timeout(c, left);
        match c.next_frame() {
            Ok(f) if f.ty == ty::EVENT && f.stream == 0 => {
                if let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload) {
                    out.push((Instant::now(), *doc));
                }
            }
            Ok(_) => {}
            Err(_) => return out,
        }
    }
}

fn follow(c: &mut Client, interval_ms: Option<u64>) -> u64 {
    let r: StatusFollowReply = c.request(Op::StatusFollow(StatusFollow { interval_ms })).unwrap();
    r.interval_ms
}

#[test]
fn the_status_document_has_its_documented_shape() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "status-test/1").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    assert!(c.welcome.features.iter().any(|f| f == "status"), "{:?}", c.welcome.features);
    assert_eq!(c.welcome.proto, PROTO);
    create(&mut c, "t1", &["sh", "-c", "echo ready; exec sleep 100"], 100, 30);
    create(&mut c, "t2", &["sh", "-c", "echo also; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "t1", Role::Own, None);
    // A spawn failure is a recent error, with its terminal's id.
    let bad = c.request::<CreateReply>(Op::Create(Create {
        id: "nope".into(),
        argv: Some(vec!["/no/such/program".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    }));
    assert_eq!(bad.unwrap_err().code(), Some(code::SPAWN_FAILED));
    std::thread::sleep(Duration::from_millis(300));

    let raw = c.request_raw(Op::Status).unwrap();
    let v: Value = serde_json::from_slice(&raw).unwrap();
    let doc: StatusReply = serde_json::from_slice(&raw).unwrap();
    let doc = doc.status;
    let golden: Value = serde_json::from_str(include_str!("fixtures/status-shape.json")).unwrap();
    assert_eq!(
        shape(&v["status"]),
        golden,
        "the document's keys and types moved; PROTOCOL.md and the golden file say what they are"
    );

    let dm = &doc.daemon;
    assert_eq!((dm.proto, dm.exiting, dm.connections), (PROTO, false, 1));
    // `exit_reason` comes only with `exiting: true`: an ordinary document has no such key.
    assert!(v["status"]["daemon"].get("exit_reason").is_none(), "{}", v["status"]["daemon"]);
    assert_eq!(dm.holder.pid, d.pid());
    assert_eq!(dm.brain.pid, c.welcome.pid.unwrap());
    assert_eq!(dm.brain.generation, 1);
    assert_eq!(dm.brain.last_start.reason, "first");
    assert_eq!(dm.brain.restarts, BrainRestarts::default());
    assert!(dm.holder.rss.unwrap() > 0 && dm.brain.rss.unwrap() > 0);
    assert_eq!(dm.socket, d.socket.display().to_string());
    assert_eq!(dm.env.source, "daemon");
    assert!(dm.started_at <= doc.at && dm.brain.started_at <= doc.at);
    let ids: Vec<_> = doc.terminals.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["t1", "t2"]);
    let t1 = &doc.terminals[0];
    assert_eq!((t1.cols, t1.rows, t1.handle, t1.flow.as_str()), (100, 30, s.handle, "live"));
    assert_eq!(t1.restored, None, "started under this brain");
    assert!(t1.last_output_at.is_some() && t1.seq > 0);
    assert_eq!(t1.subscribers.len(), 1);
    let sub = &t1.subscribers[0];
    assert_eq!(
        (sub.client.as_str(), sub.role, sub.mode, sub.flow),
        ("status-test/1", Role::Own, Mode::Raw, Flow::Block)
    );
    assert_eq!(sub.pid, Some(std::process::id()), "the subscriber's pid, from its credentials");
    assert!(doc.terminals[1].subscribers.is_empty());
    let e = &doc.errors[0];
    assert_eq!((e.code.as_str(), e.id.as_deref(), e.count), ("spawn_failed", Some("nope"), 1));
}

#[test]
fn status_follow_pushes_on_change_no_sooner_than_its_interval_and_keeps_alive() {
    // A save is a change too (`saved_seq`), and the flood's last one comes up to a snapshot
    // interval after its output ends. At 200 ms that is well before its rate crosses zero (a
    // second later): at the default 2 s it could land after, in the quiet this test then expects.
    const KEEPALIVE_MS: u64 = 1500;
    const FAST_INTERVAL_MS: u64 = 250;
    const SLOW_INTERVAL_MS: u64 = 750;
    // All timing checks compare the daemon's own `doc.at` stamps (never the test process's
    // receive clock) with small slack for `build()` work between stamping `at` and `Instant::now()`.
    const INTERVAL_SLACK_MS: u64 = 25;
    const KEEPALIVE_SLACK_MS: u64 = 100;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-keepalive-ms",
        "1500",
        "--status-rate-window-ms",
        "1000",
        "--snapshot-interval-ms",
        "200",
    ]);
    let mut c = d.client();
    create(&mut c, "quiet", &["sh", "-c", "exec sleep 100"], 80, 24);

    // Connect both followers before either follows so `daemon.connections` stays constant.
    // `f_slow` runs at 750 ms while `f` drives the status tick at 250 ms, exercising per-follower
    // interval throttling even while the tick loop runs faster.
    let mut f_slow = d.client();
    let mut f = d.client();
    assert_eq!(follow(&mut f_slow, Some(SLOW_INTERVAL_MS)), SLOW_INTERVAL_MS);
    let (_, mut slow_prev) = next_status(&mut f_slow);
    assert_eq!(slow_prev.terminals.len(), 1);

    assert_eq!(follow(&mut f, Some(10)), FAST_INTERVAL_MS, "an interval below the floor is clamped");
    let (_, first) = next_status(&mut f);
    assert_eq!(first.terminals.len(), 1);

    // Quiet: the very next document is the keepalive, no sooner than the keepalive interval.
    let (_, ka) = next_status(&mut f);
    assert_eq!(ka.terminals.len(), 1);
    let ka_gap = ka.at.saturating_sub(first.at);
    assert!(
        ka_gap >= KEEPALIVE_MS - KEEPALIVE_SLACK_MS,
        "a quiet daemon pushed before keepalive ({ka_gap} ms after first), differing in {:?}",
        differing(&first, &ka)
    );
    let (_, slow_ka) = next_status(&mut f_slow);
    let slow_ka_gap = slow_ka.at.saturating_sub(slow_prev.at);
    assert!(
        slow_ka_gap >= KEEPALIVE_MS - KEEPALIVE_SLACK_MS,
        "slow follower got a quiet push before keepalive ({slow_ka_gap} ms), differing in {:?}",
        differing(&slow_prev, &slow_ka)
    );
    slow_prev = slow_ka;

    // A change (a terminal starting) is pushed no sooner than the interval. The producer emits
    // output only when nudged on stdin so the test never races wall-clock burst rates.
    create(
        &mut c,
        "flood",
        &[
            "sh",
            "-c",
            "while IFS= read -r cmd; do [ \"$cmd\" = stop ] && break; printf 'out:%s\\n' \"$cmd\"; done; printf 'DONE\\n'; exec sleep 100",
        ],
        80,
        24,
    );
    let mut prev = ka;
    loop {
        let (_, doc) = next_status(&mut f);
        let gap = doc.at.saturating_sub(prev.at);
        if doc.terminals.len() == 2 {
            assert!(
                gap >= FAST_INTERVAL_MS - INTERVAL_SLACK_MS,
                "change document {gap} ms after previous, under the {FAST_INTERVAL_MS} ms interval"
            );
            prev = doc;
            break;
        }
        // Only a keepalive may arrive before the new terminal appears.
        assert!(
            gap >= KEEPALIVE_MS - KEEPALIVE_SLACK_MS,
            "unexpected document before flood appeared ({gap} ms), differing in {:?}",
            differing(&prev, &doc)
        );
        prev = doc;
    }

    fn flood_of(doc: &Status) -> &StatusTerminal {
        doc.terminals.iter().find(|t| t.id == "flood").expect("flood terminal in status")
    }

    // While output flows (driven by five discrete nudges), each advance in `seq` is pushed with
    // positive `out_bps`, never sooner than the follower's interval (by daemon-stamped `doc.at`).
    let sub = subscribe(&mut c, "flood", Role::Own, None);
    let mut raw_seen = Seen::default();
    let mut output_pushes = 0usize;
    for step in 0..5 {
        c.input(sub.handle, format!("s{step}\n").as_bytes()).unwrap();
        let needle = format!("out:s{step}\r\n");
        read_until(&mut c, &mut raw_seen, 20, |s| tail_contains(&s.output, needle.as_bytes()));
        let target_seq = raw_seen.next_seq.unwrap();
        let before_seq = flood_of(&prev).seq;
        loop {
            let (_, doc) = next_status(&mut f);
            let gap = doc.at.saturating_sub(prev.at);
            assert!(
                gap >= FAST_INTERVAL_MS - INTERVAL_SLACK_MS,
                "step {step}: two documents {gap} ms apart, under the {FAST_INTERVAL_MS} ms interval"
            );
            let cur_seq = flood_of(&doc).seq;
            if cur_seq > before_seq {
                output_pushes += 1;
            }
            prev = doc;
            if cur_seq >= target_seq {
                break;
            }
        }
        assert!(
            flood_of(&prev).out_bps > 0,
            "step {step}: expected positive out_bps when seq reached {}",
            flood_of(&prev).seq
        );
    }
    assert!(output_pushes >= 5, "expected at least 5 output-driven pushes, saw {output_pushes}");

    // Stop the producer; wait deterministically on raw output for DONE so `final_seq` is exact.
    c.input(sub.handle, b"stop\n").unwrap();
    read_until(&mut c, &mut raw_seen, 20, |s| tail_contains(&s.output, b"DONE\r\n"));
    let final_seq = raw_seen.next_seq.unwrap();

    // Wait for the daemon to report final_seq saved and both rates back at zero, verifying interval
    // pacing on every intermediate document.
    let zero = loop {
        let (_, doc) = next_status(&mut f);
        let gap = doc.at.saturating_sub(prev.at);
        assert!(
            gap >= FAST_INTERVAL_MS - INTERVAL_SLACK_MS,
            "drain: two documents {gap} ms apart, under the {FAST_INTERVAL_MS} ms interval"
        );
        prev = doc;
        let t = flood_of(&prev);
        if t.seq == final_seq && t.saved_seq == Some(final_seq) && t.out_bps == 0 && t.in_bps == 0 {
            break prev.clone();
        }
    };

    // Every document `f_slow` received while `f` ticked every 250 ms respected its own 750 ms floor.
    let mut slow_docs = 0usize;
    loop {
        let (_, doc) = next_status(&mut f_slow);
        let gap = doc.at.saturating_sub(slow_prev.at);
        assert!(
            gap >= SLOW_INTERVAL_MS - INTERVAL_SLACK_MS,
            "slow follower got two documents {gap} ms apart, under its {SLOW_INTERVAL_MS} ms interval"
        );
        slow_prev = doc;
        slow_docs += 1;
        if let Some(t) = slow_prev.terminals.iter().find(|t| t.id == "flood")
            && t.seq == final_seq
            && t.saved_seq == Some(final_seq)
            && t.out_bps == 0
            && t.in_bps == 0
        {
            break;
        }
    }
    assert!(slow_docs >= 1);

    // Once saved and at zero rate, the daemon is quiet again: nothing arrives before the keepalive.
    let (_, after_zero) = next_status(&mut f);
    let after_gap = after_zero.at.saturating_sub(zero.at);
    assert!(
        after_gap >= KEEPALIVE_MS - KEEPALIVE_SLACK_MS,
        "document {after_gap} ms after rate reached zero (before keepalive), differing in {:?}",
        differing(&zero, &after_zero)
    );
}

/// The paths at which two status documents differ (leaves only), for a failure's message.
fn differing(a: &Status, b: &Status) -> Vec<String> {
    fn walk(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                    walk(
                        &format!("{path}.{k}"),
                        x.get(k).unwrap_or(&Value::Null),
                        y.get(k).unwrap_or(&Value::Null),
                        out,
                    );
                }
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
                for (i, (p, q)) in x.iter().zip(y).enumerate() {
                    walk(&format!("{path}[{i}]"), p, q, out);
                }
            }
            _ if a != b => out.push(format!("{path}: {a} -> {b}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk("", &json!(a), &json!(b), &mut out);
    out
}

/// One burst of output counts as a change for the interval it lands in, not for the whole rate
/// window after it (PROTOCOL.md: "while any terminal produces output or takes input").
#[test]
fn a_burst_of_output_is_one_change_not_a_window_of_them() {
    let d =
        Daemon::start_with(&["--idle-exit", "0", "--status-keepalive-ms", "60000", "--status-rate-window-ms", "5000"]);
    let mut c = d.client();
    let mut f = d.client();
    assert_eq!(follow(&mut f, Some(250)), 250);
    let _ = next_status(&mut f);
    assert!(statuses_for(&mut f, 1.0).is_empty(), "an empty, quiet daemon pushed");
    create(&mut c, "hi", &["sh", "-c", "echo hi; exec sleep 100"], 80, 24);
    // The terminal appearing, and its one burst: a few documents, then quiet while the 5 s rate
    // decays (the old rule pushed every 250 ms until it reached zero: about 20).
    let docs = statuses_for(&mut f, 4.0);
    assert!(!docs.is_empty() && docs.len() <= 4, "{} documents for one burst of output", docs.len());
}

#[test]
fn status_followers_dont_keep_an_empty_daemon_and_hear_it_leave() {
    let d = Daemon::start_with(&["--idle-exit", "1"]);
    let mut f = d.client();
    follow(&mut f, None);
    let (_, first) = next_status(&mut f);
    assert!(!first.daemon.exiting);
    // Only a status follower is connected: the namespace leaves, and tells it.
    let until = Instant::now() + Duration::from_secs(10);
    let last = loop {
        assert!(Instant::now() < until, "the daemon stayed for a status follower\n{}", d.log());
        let (_, doc) = next_status(&mut f);
        if doc.daemon.exiting {
            break doc;
        }
    };
    assert!(last.terminals.is_empty());
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::IDLE), "the idle rule, and it says so");
    assert!(first.daemon.exit_reason.is_none(), "a reason in a document before the last");
    // The name goes with the last document: a connect finds nothing (never a socket that accepts,
    // hangs and resets), and a new daemon can take the name at once.
    let left = Instant::now();
    loop {
        match std::os::unix::net::UnixStream::connect(&d.socket) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            r => assert!(
                left.elapsed() < Duration::from_millis(300),
                "the socket outlived the last document: {r:?}\n{}",
                d.log()
            ),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut next = std::process::Command::new(bin())
        .arg("--socket")
        .arg(&d.socket)
        .args(["--idle-exit", "0", "--env-source", "daemon"])
        .stderr(std::fs::File::create(d.dir.join("next.log")).unwrap())
        .spawn()
        .unwrap();
    let up = (|| {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if let Some(st) = next.try_wait().unwrap() {
                return Err(format!("{st}: {}", std::fs::read_to_string(d.dir.join("next.log")).unwrap_or_default()));
            }
            if let Ok(c) = Client::connect(&d.socket, "test") {
                return Ok(c.welcome.instance);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("no answer".into())
    })();
    unsafe { libc::kill(next.id() as i32, libc::SIGTERM) };
    let _ = next.wait();
    let instance = up.expect("a new daemon could not take the name right after the namespace left");
    assert_ne!(instance.as_deref(), Some(first.daemon.instance.as_str()), "the old namespace answered");
    assert!(f.next_frame().is_err(), "the connection closes after the last document");
}

#[test]
fn stop_sends_followers_a_last_document_with_no_terminals() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "exec sleep 100"], 80, 24);
    let mut f = d.client();
    follow(&mut f, None);
    let (_, first) = next_status(&mut f);
    assert_eq!(first.terminals.len(), 1);
    let _: Empty = c.request(Op::Stop).unwrap();
    let last = loop {
        let (_, doc) = next_status(&mut f);
        if doc.daemon.exiting {
            break doc;
        }
    };
    assert!(last.terminals.is_empty(), "every terminal ended before the last document");
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
}

/// `saved_seq` says where a crash now would bring a terminal back to: once its output is saved
/// (the snapshot interval) it reaches the terminal's `seq` — a change, so a follower hears it —
/// and a crash then restores it exactly there.
#[test]
fn saved_seq_says_where_a_crash_restores_to() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--snapshot-interval-ms", "300"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo saved-marker; exec sleep 100"], 80, 24);
    let mut f = d.client();
    follow(&mut f, Some(250));
    let saved = loop {
        let (_, doc) = next_status(&mut f);
        if let Some(t) = doc.terminals.iter().find(|t| t.id == "t")
            && t.seq > 0
            && t.saved_seq == Some(t.seq)
        {
            break t.seq;
        }
    };
    let brain = c.welcome.pid.unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let t = doc.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(
        (t.restored.as_deref(), t.unseen, t.seq, t.saved_seq),
        (Some("exact"), Some(0), saved, Some(saved)),
        "{}",
        d.log()
    );
}

#[test]
fn a_brain_crash_and_an_upgrade_are_in_the_next_brains_status() {
    let d = Daemon::start();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo before; exec sleep 100"], 80, 24);
    std::thread::sleep(Duration::from_millis(2500)); // a snapshot is taken
    let brain = c.welcome.pid.unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let b = &doc.daemon.brain;
    assert_eq!((b.generation, b.restarts.crash, b.last_start.reason.as_str()), (2, 1, "crash"));
    assert_eq!(b.last_start.exit.as_ref().and_then(|e| e.signal.as_deref()), Some("KILL"));
    assert_eq!(b.last_start.restored.exact + b.last_start.restored.snapshot + b.last_start.restored.blank, 1);
    assert!(doc.terminals[0].restored.is_some(), "a restored terminal says how it came back");
    assert!(doc.daemon.snapshots.bytes > 0, "the store holds the terminal's snapshot");
    let e = doc.errors.iter().find(|e| e.code == "brain_crash").expect("the crash is a recent error");
    assert!(e.message.contains("SIGKILL"), "{}", e.message);

    let r: UpgradeReply = c.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(r.generation, 2);
    assert_eq!(c.next_frame().unwrap_err().code(), Some(code::RESTART));
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let b = &doc.daemon.brain;
    assert_eq!((b.generation, b.restarts.crash, b.restarts.upgrade), (3, 1, 1));
    assert_eq!((b.last_start.reason.as_str(), b.last_start.exit.is_none()), ("upgrade", true));
    assert_eq!((b.last_start.restored.exact, b.last_start.unseen), (1, 0));
    assert_eq!(doc.terminals[0].restored.as_deref(), Some("exact"));
}

/// `saved_seq` is the holder's word, not the brain's hope. A holder with no descriptor to spare
/// can't take a screen the brain sends it to save: the kernel closes it on the way, and the
/// holder keeps the one it had. It tells the brain so (hold 2.3: `snapshot_kept`,
/// `snapshot_lost`), and the status document goes on saying where a crash would really bring the
/// terminal back to. It used to say the newer `seq` from the moment the brain sent the screen. A
/// test hook fills the holder's table for each read of the link while a file exists.
#[cfg(feature = "test-hooks")]
#[test]
fn saved_seq_is_the_holders_word_when_it_cannot_keep_a_screen() {
    use std::os::unix::process::CommandExt;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, dir| {
        cmd.env("G3D_TERMD_TEST_HOLDER_FULL_FILE", dir.join("holder-full"));
        // A small table, so filling it for a read is quick.
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: 256, rlim_max: 256 };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let full = d.dir.join("holder-full");
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo one; read x; echo two; exec sleep 100"], 80, 24);
    let s: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let term = |c: &mut Client| c.request::<StatusReply>(Op::Status).unwrap().status.terminals.remove(0);
    let until = Instant::now() + Duration::from_secs(20);
    let first = loop {
        let t = term(&mut c);
        if t.seq > 0 && t.saved_seq == Some(t.seq) {
            break t.seq;
        }
        assert!(Instant::now() < until, "the first screen was never saved\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    };

    // The holder has no descriptor for the next one.
    std::fs::write(&full, b"").unwrap();
    c.input(s.handle, b"\r").unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while term(&mut c).seq == first {
        assert!(Instant::now() < until, "the program never printed again");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Several intervals of trying: `saved_seq` never moves past the screen the holder keeps.
    let watch = Instant::now() + Duration::from_millis(1500);
    let mut now = term(&mut c);
    while Instant::now() < watch {
        now = term(&mut c);
        assert_eq!(now.saved_seq, Some(first), "saved_seq ran ahead of the holder (seq {})\n{}", now.seq, d.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(now.seq > first);
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    let unsaved = st.errors.iter().find(|e| e.code == "unsaved").unwrap_or_else(|| panic!("{:?}", st.errors));
    assert_eq!(unsaved.id.as_deref(), Some("t"));
    assert!(unsaved.count >= 2, "it tried again each interval: {unsaved:?}");
    let log = d.log();
    assert_eq!(log.matches("no descriptor left to keep its saved screen").count(), 1, "the holder says it once\n{log}");

    // And that is where a crash brings it back to: what the document said was unsaved is the loss.
    unsafe { libc::kill(c.welcome.pid.unwrap() as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let t = term(&mut c);
    assert_eq!(
        (t.restored.as_deref(), t.unseen, t.seq),
        (Some("snapshot"), Some(now.seq - first), now.seq),
        "{}",
        d.log()
    );

    // With room again, the next interval's screen is kept, and the document says so.
    std::fs::remove_file(&full).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let t = term(&mut c);
        if t.saved_seq == Some(t.seq) {
            break;
        }
        assert!(Instant::now() < until, "the screen was not saved once the holder had room: {t:?}\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(d.log().contains("its screen is saved again"), "{}", d.log());
}

/// No document is sent for gauges alone. A terminal's history rows and memory are sampled
/// together about once a second, and memory was a gauge while `scrollback_rows` counted as a
/// change: the sample that came after a burst of output pushed a document of its own, up to a
/// second and a half after the output, whenever the count had moved. (It is what made the
/// throttling gate above fail on a busy machine: `.terminals[1].scrollback_rows: 13977 ->
/// 13945`, 268 ms after the rate had reached zero.) Here a terminal prints fifty lines at a
/// keystroke, six times; every document a follower gets differs from the one before it in
/// something that is not a gauge.
#[test]
fn no_document_is_sent_for_gauges_alone() {
    let d =
        Daemon::start_with(&["--idle-exit", "0", "--status-rate-window-ms", "300", "--snapshot-interval-ms", "100"]);
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "while read line; do seq 1 50; done"], 40, 5);
    let s: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let mut f = d.client();
    assert_eq!(follow(&mut f, Some(250)), 250);
    let (_, mut prev) = next_status(&mut f);
    // What a document may differ in without that being a reason to send it.
    let gauge = |path: &str| {
        let field = path.split(": ").next().unwrap_or(path);
        [".at", ".rss", ".bytes", ".resident", ".compressed", ".queued", ".processes", ".scrollback_rows"]
            .iter()
            .any(|g| field.ends_with(g))
            // A rate is a reason only as it leaves or reaches zero.
            || ((field.ends_with("_bps")) && !path.contains(": 0 ->") && !path.ends_with("-> 0"))
    };
    let mut sent = 0;
    for burst in 0..6 {
        c.input(s.handle, b"\r").unwrap();
        for (_, doc) in statuses_for(&mut f, 2.2) {
            let diff = differing(&prev, &doc);
            assert!(
                diff.iter().any(|p| !gauge(p)),
                "burst {burst}: a document that differs from the one before it only in gauges: {diff:?}"
            );
            prev = doc;
            sent += 1;
        }
    }
    assert!(sent >= 12, "only {sent} documents for six bursts: the follower was not following");
    assert!(prev.terminals[0].scrollback_rows > 200, "the bursts left history: {}", prev.terminals[0].scrollback_rows);
}

/// Event-driven FIFO gate for `G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE` /
/// `G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE`: once armed, parks the owner thread right after
/// `handle_op` replies and right before `Owner::handle`'s trailing `publish_subs()` /
/// `publish_flow()`, letting an off-owner `Op::Status` prove the state was published before the
/// reply went out on the wire.
#[cfg(feature = "test-hooks")]
struct PrePublishGate {
    entered: std::fs::File,
    hold_path: std::path::PathBuf,
    hold: Option<std::fs::File>,
}

#[cfg(feature = "test-hooks")]
impl PrePublishGate {
    fn prepare(dir: &std::path::Path) -> Self {
        let entered_path = dir.join("pre-publish-entered.fifo");
        let hold_path = dir.join("pre-publish-hold.fifo");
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
        assert_eq!(rustix::event::poll(&mut pfds, Some(&ts)).unwrap(), 1, "timed out waiting for pre-publish hold");
        let mut mark = [0u8; 2];
        self.entered.read_exact(&mut mark).unwrap();
        assert_eq!(&mark, b"h\n");
    }

    fn release_one(&mut self) {
        use std::io::Write;
        let f = self.hold.as_mut().expect("gate armed");
        f.write_all(b"g").unwrap();
    }

    fn disarm(&mut self) {
        let _ = std::fs::remove_file(&self.hold_path);
        // Dropping the last O_RDWR handle sends EOF to any owner thread already blocked in read().
        self.hold = None;
    }
}

#[cfg(feature = "test-hooks")]
impl Drop for PrePublishGate {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Every op that mutates subscription state, `last_writer`, or paste state must publish it before
/// replying, so an off-owner `Op::Status` immediately after the reply (with no barrier) sees the
/// new state even while the owner thread is parked ahead of `Owner::handle`'s trailing
/// `publish_subs()`.
#[cfg(feature = "test-hooks")]
#[test]
fn status_reflects_subs_writer_and_paste_before_reply() {
    let d = Daemon::start_env(
        &["--idle-exit", "0", "--snapshot-interval-ms", "0"],
        &[
            ("G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE", "pre-publish-entered.fifo"),
            ("G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE", "pre-publish-hold.fifo"),
        ],
    );
    let mut gate = PrePublishGate::prepare(&d.dir);

    let mut obs = Client::connect(&d.socket, "observer").unwrap();
    obs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    create(
        &mut obs,
        "t",
        &[
            "sh",
            "-c",
            "stty raw -echo; printf '\\033[?1002h\\033[?1006h'; \
             i=1; while [ $i -le 40 ]; do printf 'line-%02d\\r\\n' $i; i=$((i+1)); done; \
             printf 'READY\\r\\n'; exec cat",
        ],
        80,
        10,
    );
    // Arm right after `create` (which doesn't run `Owner::handle`) and step the setup
    // Subscribe/Unsubscribe through the gate so arming never races a prior ungated op's
    // trailing hook check.
    gate.arm();

    // Wait deterministically for the scrollback and mouse tracking modes to land.
    {
        let mut setup = d.client();
        let ss = subscribe(&mut setup, "t", Role::Watch, None);
        gate.wait_entered(5);
        gate.release_one();
        let mut seen = Seen::default();
        read_until(&mut setup, &mut seen, 5, |s| {
            plain(&viewer(80, 10, &s.bytes)).contains("READY")
                && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse && m.mouse_sgr))
        });
        let _: Empty = setup.request(Op::Unsubscribe(HandleOnly { handle: ss.handle })).unwrap();
        gate.wait_entered(5);
        gate.release_one();
    }

    let term = |obs: &mut Client| -> StatusTerminal {
        obs.request::<StatusReply>(Op::Status).unwrap().status.terminals.into_iter().find(|t| t.id == "t").unwrap()
    };

    let mut a = Client::connect(&d.socket, "client-a").unwrap();
    let mut c = Client::connect(&d.socket, "client-c").unwrap();
    for cli in [&mut a, &mut c] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let a_conn = a.welcome.conn.unwrap();
    let c_conn = c.welcome.conn.unwrap();

    // 1. Subscribe (with initial viewport)
    let sa: SubscribeReply = a
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Attach,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: Some(Size { cols: 100, rows: 30 }),
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }))
        .unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    let sub_a = t.subscribers.iter().find(|s| s.conn == a_conn).expect("new sub visible before trailing publish");
    assert_eq!(sub_a.client, "client-a");
    assert_eq!((sub_a.role, sub_a.mode, sub_a.flow, sub_a.view), (Role::Attach, Mode::Raw, Flow::Lossy, 0));
    assert_eq!(sub_a.viewport, Some(Size { cols: 100, rows: 30 }));
    gate.release_one();

    // 2. Viewport
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 120, rows: 40 })).unwrap();
    gate.wait_entered(5);
    let sub_a = term(&mut obs).subscribers.into_iter().find(|s| s.conn == a_conn).unwrap();
    assert_eq!(sub_a.viewport, Some(Size { cols: 120, rows: 40 }));
    gate.release_one();

    // 3. Take (durable, with resize)
    let _: TakeReply =
        a.request(Op::Take(Take { handle: sa.handle, cols: Some(90), rows: Some(12), ..Default::default() })).unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!((t.cols, t.rows), (90, 12));
    assert_eq!(t.owner.as_ref().map(|o| o.conn), Some(a_conn));
    let sub_a = t.subscribers.iter().find(|s| s.conn == a_conn).unwrap();
    assert_eq!((sub_a.role, sub_a.flow), (Role::Own, Flow::Block));
    gate.release_one();

    // 4. View (scroll back)
    let vr: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(5), live: None })).unwrap();
    assert_eq!(vr.offset, 5);
    gate.wait_entered(5);
    let sub_a = term(&mut obs).subscribers.into_iter().find(|s| s.conn == a_conn).unwrap();
    assert_eq!(sub_a.view, 5);
    gate.release_one();

    // 5. Resize (clears scrolled-back view via announce_size)
    let _: Empty = a.request(Op::Resize(Resize { handle: sa.handle, cols: 85, rows: 11 })).unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!((t.cols, t.rows), (85, 11));
    assert_eq!(t.subscribers.iter().find(|s| s.conn == a_conn).unwrap().view, 0);
    gate.release_one();

    // 6. Release (with restore size while scrolled back -> role, flow, owner, and cleared view)
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(5), live: None })).unwrap();
    gate.wait_entered(5);
    assert_eq!(term(&mut obs).subscribers.iter().find(|s| s.conn == a_conn).unwrap().view, 5);
    gate.release_one();

    let _: ReleaseReply =
        a.request(Op::Release(Release { handle: sa.handle, restore: Some(Size { cols: 80, rows: 10 }) })).unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!((t.cols, t.rows), (80, 10));
    assert_eq!(t.owner, None);
    let sub_a = t.subscribers.iter().find(|s| s.conn == a_conn).unwrap();
    assert_eq!((sub_a.role, sub_a.flow, sub_a.view), (Role::Attach, Flow::Lossy, 0));
    gate.release_one();

    // 7. Take (transient, with resize while scrolled back -> clears view before reply too)
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(5), live: None })).unwrap();
    gate.wait_entered(5);
    gate.release_one();

    let _: TakeReply = a
        .request(Op::Take(Take {
            handle: sa.handle,
            cols: Some(95),
            rows: Some(12),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!((t.cols, t.rows), (95, 12));
    assert_eq!(t.owner.as_ref().map(|o| (o.conn, o.transient)), Some((a_conn, true)));
    let sub_a = t.subscribers.iter().find(|s| s.conn == a_conn).unwrap();
    assert_eq!((sub_a.role, sub_a.flow, sub_a.view), (Role::Own, Flow::Block, 0));
    gate.release_one();

    // 8. Key (snaps scrolled-back view to live + sets last_writer before reply)
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(4), live: None })).unwrap();
    gate.wait_entered(5);
    gate.release_one();

    let _: WrittenReply = a
        .request(Op::Key(Key {
            handle: sa.handle,
            code: "KeyX".into(),
            key: "x".into(),
            text: "x".into(),
            ..Default::default()
        }))
        .unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!(t.subscribers.iter().find(|s| s.conn == a_conn).unwrap().view, 0);
    assert_eq!(t.last_writer.as_ref().map(|w| (w.conn, w.client.as_str())), Some((a_conn, "client-a")));
    gate.release_one();

    // 9. Mouse press from conn C (snaps C's scrolled-back view + switches last_writer before reply)
    let sc: SubscribeReply = c.request(sub_req("t", Mode::Raw, Role::Attach, None, None)).unwrap();
    gate.wait_entered(5);
    assert!(term(&mut obs).subscribers.iter().any(|s| s.conn == c_conn));
    gate.release_one();

    let _: ViewReply = c.request(Op::View(View { handle: sc.handle, delta: Some(4), live: None })).unwrap();
    gate.wait_entered(5);
    assert_eq!(term(&mut obs).subscribers.iter().find(|s| s.conn == c_conn).unwrap().view, 4);
    gate.release_one();

    let _: WrittenReply = c
        .request(Op::Mouse(Mouse {
            handle: sc.handle,
            action: MouseAction::Press,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!(t.subscribers.iter().find(|s| s.conn == c_conn).unwrap().view, 0);
    assert_eq!(t.last_writer.as_ref().map(|w| (w.conn, w.client.as_str())), Some((c_conn, "client-c")));
    gate.release_one();

    let _: WrittenReply = c
        .request(Op::Mouse(Mouse {
            handle: sc.handle,
            action: MouseAction::Release,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    gate.wait_entered(5);
    gate.release_one();

    // 10. Paste (streaming chunk sets last_writer, snaps view, publishes open paste with
    // idle_since before reply; final chunk clears paste before reply).
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(4), live: None })).unwrap();
    gate.wait_entered(5);
    gate.release_one();

    let _: WrittenReply = a
        .request(Op::Paste(Paste { handle: sa.handle, text: "hi".into(), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert_eq!(t.subscribers.iter().find(|s| s.conn == a_conn).unwrap().view, 0);
    assert_eq!(t.last_writer.as_ref().map(|w| w.conn), Some(a_conn));
    let p = t.paste.as_ref().expect("open paste visible before reply");
    assert_eq!(p.conn, a_conn);
    assert!(p.idle_since.is_some(), "idle_since published before reply: {p:?}");
    gate.release_one();

    let _: WrittenReply = a
        .request(Op::Paste(Paste { handle: sa.handle, text: "!".into(), allow_unsafe: None, more: Some(false) }))
        .unwrap();
    gate.wait_entered(5);
    assert_eq!(term(&mut obs).paste, None, "finished paste cleared before reply");
    gate.release_one();

    // 11. Error reply after partial state change: UNSAFE_PASTE snaps scrolled-back view before
    // returning the error reply.
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(4), live: None })).unwrap();
    gate.wait_entered(5);
    assert_eq!(term(&mut obs).subscribers.iter().find(|s| s.conn == a_conn).unwrap().view, 4);
    gate.release_one();

    let err = a
        .request::<WrittenReply>(Op::Paste(Paste {
            handle: sa.handle,
            text: "a\nb".into(),
            allow_unsafe: Some(false),
            more: None,
        }))
        .unwrap_err();
    assert_eq!(err.code(), Some(code::UNSAFE_PASTE));
    gate.wait_entered(5);
    assert_eq!(
        term(&mut obs).subscribers.iter().find(|s| s.conn == a_conn).unwrap().view,
        0,
        "view snapped before UNSAFE_PASTE error reply"
    );
    gate.release_one();

    // 12. Unsubscribe (removes A, clears last_writer, restores transient lease pre-lease size).
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    gate.wait_entered(5);
    let t = term(&mut obs);
    assert!(!t.subscribers.iter().any(|s| s.conn == a_conn), "unsubscribed conn gone before reply");
    assert_eq!(t.last_writer, None);
    assert_eq!((t.cols, t.rows), (80, 10));
    gate.release_one();

    gate.disarm();
}

/// `stats.slow.flow` also publishes before the reply: demoting a paused blocking owner via `take`
/// transitions `flow` from `"blocked"` to `"live"` ahead of `TakeReply`, even while the owner is
/// held before `Owner::handle`'s trailing publish.
#[cfg(feature = "test-hooks")]
#[test]
fn status_flow_updates_before_reply_when_demoting_blocked_owner() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--snapshot-interval-ms",
            "0",
            "--block-high",
            "4096",
            "--block-low",
            "1024",
            "--status-min-interval-ms",
            "20",
            "--status-interval-ms",
            "20",
        ],
        &[
            ("G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE", "pre-publish-entered.fifo"),
            ("G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE", "pre-publish-hold.fifo"),
        ],
    );
    let mut gate = PrePublishGate::prepare(&d.dir);

    let mut obs = d.client();
    create(&mut obs, "t", &["yes"], 80, 24);

    let mut stalled = stalled_client(&d);
    let stalled_conn = stalled.welcome.conn.unwrap();
    let _ss = subscribe(&mut stalled, "t", Role::Own, Some(Flow::Block));

    // Wait event-driven via status_follow until the stalled owner trips flow == "blocked".
    let mut sf = d.client();
    follow(&mut sf, Some(20));
    loop {
        let (_, doc) = next_status(&mut sf);
        if doc.terminals.iter().any(|t| t.id == "t" && t.flow == "blocked") {
            break;
        }
    }

    // Arm before `taker`'s Subscribe (at this point `flow == "blocked"` already proved
    // `stalled`'s Subscribe left `Owner::handle` and entered `Owner::run`'s PTY read loop)
    // and step `taker`'s Subscribe through the gate so arming never races an earlier op.
    gate.arm();

    let mut taker = d.client();
    let taker_conn = taker.welcome.conn.unwrap();
    let st: SubscribeReply = taker.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    gate.wait_entered(5);
    gate.release_one();

    let _: TakeReply = taker.request(Op::Take(Take { handle: st.handle, ..Default::default() })).unwrap();
    gate.wait_entered(5);
    let t = obs.request::<StatusReply>(Op::Status).unwrap().status.terminals.into_iter().find(|t| t.id == "t").unwrap();
    assert_eq!(t.flow, "live", "demoting a paused blocking owner must publish flow=live before TakeReply");
    assert_eq!(t.subscribers.iter().find(|s| s.conn == taker_conn).unwrap().role, Role::Own);
    assert_eq!(
        t.subscribers.iter().find(|s| s.conn == stalled_conn).map(|s| (s.role, s.flow)),
        Some((Role::Attach, Flow::Lossy))
    );
    gate.release_one();
    gate.disarm();
}

/// Publishing before replying must preserve wire frame ordering:
/// - `view`: `REPLY` before `REPAINT` (`REPAINT_FLAG_VIEW`);
/// - `take` (transient, with resize while both subscribers are scrolled back):
///   - taker: `REPLY` -> `EVENT owner` -> `EVENT size` -> `REPAINT(live)`;
///   - demoted old owner: `EVENT role(attach)` -> `EVENT owner` -> `EVENT size` -> `REPAINT(live)`;
/// - `key`, `mouse` (press), and `paste` (writer switches): `REPLY` before `EVENT writer`;
/// - `release` (restoring pre-lease size and prior owner while both are scrolled back):
///   - releaser: `REPLY` -> `EVENT owner` -> `EVENT size` -> `REPAINT(live)`;
///   - reinstated prior owner: `EVENT role(own)` -> `EVENT owner` -> `EVENT size` -> `REPAINT(live)`.
#[test]
fn take_view_release_and_writer_ops_preserve_wire_order() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--snapshot-interval-ms", "0"]);
    let mut a = Client::connect(&d.socket, "wire-a").unwrap();
    let mut b = Client::connect(&d.socket, "wire-b").unwrap();
    for cli in [&mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let a_conn = a.welcome.conn.unwrap();
    let b_conn = b.welcome.conn.unwrap();

    create(
        &mut a,
        "t",
        &[
            "sh",
            "-c",
            "stty raw -echo; printf '\\033[?1002h\\033[?1006h'; \
             i=1; while [ $i -le 40 ]; do printf 'line-%02d\\r\\n' $i; i=$((i+1)); done; \
             printf 'READY\\r\\n'; exec sleep 100",
        ],
        80,
        10,
    );
    let sb = subscribe(&mut b, "t", Role::Own, None);
    let mut seen_b = Seen::default();
    read_until(&mut b, &mut seen_b, 5, |s| {
        plain(&viewer(80, 10, &s.bytes)).contains("READY")
            && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse && m.mouse_sgr))
            && s.events.contains(&Event::Writer { writer: None })
    });
    assert!(b.take_backlog().is_empty());

    let sa = subscribe(&mut a, "t", Role::Attach, None);
    let mut seen_a = Seen::default();
    read_until(&mut a, &mut seen_a, 5, |s| {
        plain(&viewer(80, 10, &s.bytes)).contains("READY")
            && s.events.iter().any(|e| matches!(e, Event::Modes(m) if m.mouse && m.mouse_sgr))
            && s.events.contains(&Event::Writer { writer: None })
    });
    assert!(a.take_backlog().is_empty());

    // 1. `view` scrollback on `a`: REPLY -> REPAINT(VIEW). Also scroll `b` back for Take below.
    let req = a.send_request(Op::View(View { handle: sa.handle, delta: Some(5), live: None })).unwrap();
    let f0 = a.next_frame().unwrap();
    let f1 = a.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "ViewReply must precede REPAINT");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    let vr: ViewReply = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!(vr.offset, 5);
    assert_eq!(f1.ty, ty::REPAINT, "REPAINT must follow ViewReply");
    let (rh, _) = g3d_wire::frame::parse_repaint(&f1.payload).unwrap();
    assert_eq!(rh.flags, g3d_wire::frame::REPAINT_FLAG_VIEW);

    let _: ViewReply = b.request(Op::View(View { handle: sb.handle, delta: Some(5), live: None })).unwrap();
    assert_eq!(b.next_frame().unwrap().ty, ty::REPAINT);

    // 2. `take` (transient, with resize while both `a` and `b` are scrolled back):
    //    - taker `a`: REPLY -> EVENT owner -> EVENT size -> REPAINT(live)
    //    - old owner `b`: EVENT role(attach) -> EVENT owner -> EVENT size -> REPAINT(live)
    let req = a
        .send_request(Op::Take(Take {
            handle: sa.handle,
            cols: Some(90),
            rows: Some(12),
            transient: Some(true),
            ..Default::default()
        }))
        .unwrap();
    let f0 = a.next_frame().unwrap();
    let f1 = a.next_frame().unwrap();
    let f2 = a.next_frame().unwrap();
    let f3 = a.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "TakeReply must come first");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT owner must follow TakeReply");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f1.payload).unwrap(),
        Event::Owner { owner: Some(ref o), .. } if o.conn == a_conn && o.transient
    ));
    assert_eq!(f2.ty, ty::EVENT, "EVENT size must follow EVENT owner");
    assert!(matches!(serde_json::from_slice::<Event>(&f2.payload).unwrap(), Event::Size { cols: 90, rows: 12, .. }));
    assert_eq!(f3.ty, ty::REPAINT, "live REPAINT for cleared scrollback must follow EVENT size");
    let (rh, _) = g3d_wire::frame::parse_repaint(&f3.payload).unwrap();
    assert_eq!(rh.flags, 0);

    let b0 = b.next_frame().unwrap();
    let b1 = b.next_frame().unwrap();
    let b2 = b.next_frame().unwrap();
    let b3 = b.next_frame().unwrap();
    assert_eq!(b0.ty, ty::EVENT, "old owner must hear EVENT role first on Take");
    assert_eq!(serde_json::from_slice::<Event>(&b0.payload).unwrap(), Event::Role { role: Role::Attach, reason: None });
    assert_eq!(b1.ty, ty::EVENT, "old owner must hear EVENT owner second on Take");
    assert!(matches!(
        serde_json::from_slice::<Event>(&b1.payload).unwrap(),
        Event::Owner { owner: Some(ref o), .. } if o.conn == a_conn && o.transient
    ));
    assert_eq!(b2.ty, ty::EVENT, "old owner must hear EVENT size third on Take");
    assert!(matches!(serde_json::from_slice::<Event>(&b2.payload).unwrap(), Event::Size { cols: 90, rows: 12, .. }));
    assert_eq!(b3.ty, ty::REPAINT, "old owner must hear live REPAINT fourth on Take");
    let (rh, _) = g3d_wire::frame::parse_repaint(&b3.payload).unwrap();
    assert_eq!(rh.flags, 0);

    // 3. `key` switching writer to `a`: REPLY -> EVENT writer(a).
    let req = a
        .send_request(Op::Key(Key {
            handle: sa.handle,
            code: "KeyA".into(),
            key: "a".into(),
            text: "a".into(),
            ..Default::default()
        }))
        .unwrap();
    let f0 = a.next_frame().unwrap();
    let f1 = a.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "Key WrittenReply must precede EVENT writer");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT writer must follow Key WrittenReply");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f1.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == a_conn
    ));
    // Drain `EVENT writer(a)` on `b`.
    let bf = b.next_frame().unwrap();
    assert!(matches!(
        serde_json::from_slice::<Event>(&bf.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == a_conn
    ));

    // 4. `mouse` press switching writer to `b`: REPLY -> EVENT writer(b).
    let req = b
        .send_request(Op::Mouse(Mouse {
            handle: sb.handle,
            action: MouseAction::Press,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    let f0 = b.next_frame().unwrap();
    let f1 = b.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "Mouse WrittenReply must precede EVENT writer");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT writer must follow Mouse WrittenReply");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f1.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == b_conn
    ));
    let _: WrittenReply = b
        .request(Op::Mouse(Mouse {
            handle: sb.handle,
            action: MouseAction::Release,
            button: MouseButton::Left,
            col: 1.0,
            row: 1.0,
            mods: vec![],
        }))
        .unwrap();
    // Drain `EVENT writer(b)` on `a`.
    let af = a.next_frame().unwrap();
    assert!(matches!(
        serde_json::from_slice::<Event>(&af.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == b_conn
    ));

    // 5. `paste` switching writer back to `a`: REPLY -> EVENT writer(a).
    let req = a
        .send_request(Op::Paste(Paste { handle: sa.handle, text: "p".into(), allow_unsafe: None, more: None }))
        .unwrap();
    let f0 = a.next_frame().unwrap();
    let f1 = a.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "Paste WrittenReply must precede EVENT writer");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT writer must follow Paste WrittenReply");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f1.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == a_conn
    ));
    let bf = b.next_frame().unwrap();
    assert!(matches!(
        serde_json::from_slice::<Event>(&bf.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == a_conn
    ));

    // 6. `release` restoring pre-lease size (80x10) and prior owner `b` while both are scrolled back:
    //    - releaser `a`: REPLY -> EVENT owner(b) -> EVENT size(80x10) -> REPAINT(live)
    //    - reinstated owner `b`: EVENT role(own) -> EVENT owner(b) -> EVENT size(80x10) -> REPAINT(live)
    let _: ViewReply = a.request(Op::View(View { handle: sa.handle, delta: Some(5), live: None })).unwrap();
    assert_eq!(a.next_frame().unwrap().ty, ty::REPAINT);
    let _: ViewReply = b.request(Op::View(View { handle: sb.handle, delta: Some(5), live: None })).unwrap();
    assert_eq!(b.next_frame().unwrap().ty, ty::REPAINT);

    let req = a.send_request(Op::Release(Release { handle: sa.handle, restore: None })).unwrap();
    let f0 = a.next_frame().unwrap();
    let f1 = a.next_frame().unwrap();
    let f2 = a.next_frame().unwrap();
    let f3 = a.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "ReleaseReply must come first");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT owner must follow ReleaseReply");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f1.payload).unwrap(),
        Event::Owner { owner: Some(ref o), .. } if o.conn == b_conn && !o.transient
    ));
    assert_eq!(f2.ty, ty::EVENT, "EVENT size must follow EVENT owner");
    assert!(matches!(serde_json::from_slice::<Event>(&f2.payload).unwrap(), Event::Size { cols: 80, rows: 10, .. }));
    assert_eq!(f3.ty, ty::REPAINT, "live REPAINT for cleared scrollback must follow EVENT size");
    let (rh, _) = g3d_wire::frame::parse_repaint(&f3.payload).unwrap();
    assert_eq!(rh.flags, 0);

    let b0 = b.next_frame().unwrap();
    let b1 = b.next_frame().unwrap();
    let b2 = b.next_frame().unwrap();
    let b3 = b.next_frame().unwrap();
    assert_eq!(b0.ty, ty::EVENT, "reinstated owner must hear EVENT role first on Release");
    assert_eq!(serde_json::from_slice::<Event>(&b0.payload).unwrap(), Event::Role { role: Role::Own, reason: None });
    assert_eq!(b1.ty, ty::EVENT, "reinstated owner must hear EVENT owner second on Release");
    assert!(matches!(
        serde_json::from_slice::<Event>(&b1.payload).unwrap(),
        Event::Owner { owner: Some(ref o), .. } if o.conn == b_conn && !o.transient
    ));
    assert_eq!(b2.ty, ty::EVENT, "reinstated owner must hear EVENT size third on Release");
    assert!(matches!(serde_json::from_slice::<Event>(&b2.payload).unwrap(), Event::Size { cols: 80, rows: 10, .. }));
    assert_eq!(b3.ty, ty::REPAINT, "reinstated owner must hear live REPAINT fourth on Release");
    let (rh, _) = g3d_wire::frame::parse_repaint(&b3.payload).unwrap();
    assert_eq!(rh.flags, 0);
}

/// `pump_paste` finishing paste state and flushing input before replying must still deliver
/// `WrittenReply` ahead of queued `SyncReply`s (both the paster's own and another connection's
/// held `sync`) and preserve exact PTY byte order.
#[test]
fn pump_paste_preserves_written_reply_before_own_and_other_conn_sync_replies() {
    use std::io::Write;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--snapshot-interval-ms",
        "0",
        "--input-buffer",
        "163840",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let fifo = d.dir.join("paste-go.fifo");
    let out = d.dir.join("paste.out");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let mut fifo_fd = std::fs::OpenOptions::new().read(true).write(true).open(&fifo).unwrap();

    const HALF: usize = 128 * 1024;
    const TAIL: &[u8] = b"TAIL";
    let total = HALF * 2 + TAIL.len();
    let script = format!(
        "stty raw -echo; printf 'READY\\n'; read _ < '{}'; exec head -c {total} > '{}'",
        fifo.display(),
        out.display()
    );
    let mut p = Client::connect(&d.socket, "paster").unwrap();
    let mut other = Client::connect(&d.socket, "other").unwrap();
    let mut sf = d.client();
    for cli in [&mut p, &mut other] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    create(&mut p, "t", &["sh", "-c", &script], 80, 24);
    let sp = subscribe(&mut p, "t", Role::Attach, None);
    let mut p_seen = Seen::default();
    read_until(&mut p, &mut p_seen, 10, |s| plain(&viewer(80, 24, &s.bytes)).contains("READY"));
    let so: SubscribeReply = other.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    follow(&mut sf, Some(20));

    // Chunk 1 (128 KiB) leaves ~124 KiB in `self.input` (< 160 KiB `--input-buffer`, leaving room
    // for `other`'s 4-byte `TAIL` in `p.held`), while chunk 2 (128 KiB) overflows 160 KiB and
    // stalls in `p.waiting`.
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
    let p_sync_req = p.send_request(Op::Sync(HandleOnly { handle: sp.handle })).unwrap();

    // Confirm chunk 2 is stalled (`idle_since == None`).
    loop {
        let (_, doc) = next_status(&mut sf);
        if doc.terminals.iter().any(|t| t.id == "t" && t.paste.as_ref().is_some_and(|p| p.idle_since.is_none())) {
            break;
        }
    }

    // Another connection queues held input + a `sync` behind the paste, then uses `Viewport`
    // (a synchronous owner op) as a deterministic barrier proving both reached `p.held` while
    // `other`'s `sync` has not answered yet.
    other.input(so.handle, TAIL).unwrap();
    let other_sync_req = other.send_request(Op::Sync(HandleOnly { handle: so.handle })).unwrap();
    let _: Empty = other.request(Op::Viewport(Viewport { handle: so.handle, cols: 80, rows: 24 })).unwrap();
    let other_early_sync = other.take_backlog().into_iter().any(|f| {
        f.ty == ty::REPLY && serde_json::from_slice::<ReplyHead>(&f.payload).is_ok_and(|h| h.req == other_sync_req)
    });
    assert!(!other_early_sync, "other conn's sync must stay held while paste chunk is waiting");

    // Unblock the program: `pump_paste` finishes chunk 2, flushes `chunk_b` + `TAIL`, replies
    // `WrittenReply` ahead of `p_sync_req` and `other_sync_req`, and clears `status.paste`.
    fifo_fd.write_all(b"\n").unwrap();
    let mut p_replies = Vec::new();
    while p_replies.len() < 2 {
        let f = p.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            assert!(h.ok, "{h:?}");
            p_replies.push(h.req);
        } else {
            p_seen.take(&f);
        }
    }
    assert_eq!(p_replies, [paste_req, p_sync_req], "WrittenReply must precede paster's queued SyncReply");

    loop {
        let f = other.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            if h.req == other_sync_req {
                assert!(h.ok, "{h:?}");
                break;
            }
        }
    }

    read_until(&mut p, &mut p_seen, 10, |s| s.closed);
    let got = std::fs::read(&out).unwrap();
    assert_eq!(got.len(), total);
    assert_eq!(&got[..HALF], chunk_a.as_bytes());
    assert_eq!(&got[HALF..HALF * 2], chunk_b.as_bytes());
    assert_eq!(&got[HALF * 2..], TAIL);
}

/// When paste writer A unsubscribes while B holds a `sync` behind A's paste, B must receive its
/// `SyncReply` strictly before `EVENT writer { writer: null }`.
#[test]
fn unsubscribe_of_paste_writer_sends_other_conn_sync_reply_before_writer_clear() {
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--snapshot-interval-ms",
        "0",
        "--input-buffer",
        "163840",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let mut a = Client::connect(&d.socket, "paster-a").unwrap();
    let mut b = Client::connect(&d.socket, "syncer-b").unwrap();
    let mut sf = d.client();
    for cli in [&mut a, &mut b] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let a_conn = a.welcome.conn.unwrap();
    let b_conn = b.welcome.conn.unwrap();

    create(&mut a, "t", &["sh", "-c", "stty raw -echo; printf 'READY\\r\\n'; exec sleep 100"], 80, 24);
    let sa = subscribe(&mut a, "t", Role::Attach, None);
    let mut seen_a = Seen::default();
    read_until(&mut a, &mut seen_a, 5, |s| {
        plain(&viewer(80, 24, &s.bytes)).contains("READY") && s.events.contains(&Event::Writer { writer: None })
    });
    let sb: SubscribeReply = b.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let mut seen_b = Seen::default();
    read_until(&mut b, &mut seen_b, 5, |s| s.events.contains(&Event::Writer { writer: None }));
    assert!(b.take_backlog().is_empty());
    follow(&mut sf, Some(20));

    // Chunk 1 (128 KiB) leaves room under `--input-buffer 163840` for held input; chunk 2 stalls.
    const HALF: usize = 128 * 1024;
    let _: WrittenReply = a
        .request(Op::Paste(Paste { handle: sa.handle, text: "A".repeat(HALF), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    let _paste_req = a
        .send_request(Op::Paste(Paste {
            handle: sa.handle,
            text: "B".repeat(HALF),
            allow_unsafe: None,
            more: Some(false),
        }))
        .unwrap();
    loop {
        let (_, doc) = next_status(&mut sf);
        if doc.terminals.iter().any(|t| t.id == "t" && t.paste.as_ref().is_some_and(|p| p.idle_since.is_none())) {
            break;
        }
    }
    // Drain `EVENT writer(a)` on B.
    let f = b.next_frame().unwrap();
    assert!(matches!(
        serde_json::from_slice::<Event>(&f.payload).unwrap(),
        Event::Writer { writer: Some(ref w) } if w.conn == a_conn
    ));

    // B queues held input + `sync` behind A's paste; then A writes 1 held byte so `last_writer`
    // is A again (meaning A's `unsubscribe` will emit `EVENT writer { writer: null }`).
    b.input(sb.handle, b"b").unwrap();
    let b_sync_req = b.send_request(Op::Sync(HandleOnly { handle: sb.handle })).unwrap();
    let _: Empty = b.request(Op::Viewport(Viewport { handle: sb.handle, cols: 80, rows: 24 })).unwrap();
    a.input(sa.handle, b"a").unwrap();
    let _: Empty = a.request(Op::Viewport(Viewport { handle: sa.handle, cols: 80, rows: 24 })).unwrap();

    // Drain B's `EVENT writer(b)` and `EVENT writer(a)` and confirm B's `sync` is still held.
    let mut b_ev = Seen::default();
    read_until(&mut b, &mut b_ev, 5, |s| {
        s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.conn == b_conn))
            && s.events.iter().any(|e| matches!(e, Event::Writer { writer: Some(w) } if w.conn == a_conn))
    });
    assert!(b.take_backlog().is_empty());

    // A unsubscribes: B must hear `SyncReply(b_sync_req)` strictly before `EVENT writer null`.
    let _: Empty = a.request(Op::Unsubscribe(HandleOnly { handle: sa.handle })).unwrap();
    let f0 = b.next_frame().unwrap();
    let f1 = b.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "B's SyncReply must precede EVENT writer null on A's unsubscribe");
    let head: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head.req, head.ok), (b_sync_req, true));
    assert_eq!(f1.ty, ty::EVENT, "EVENT writer null must follow B's SyncReply");
    assert_eq!(serde_json::from_slice::<Event>(&f1.payload).unwrap(), Event::Writer { writer: None });
}

/// During an upgrade `Cut` with an active transient lease and an open stalled paste, the paste
/// writer must receive `BUSY` and its queued `SyncReply` strictly before the upgrade-cut lease
/// restore events (`EVENT role("upgrade")`, `EVENT owner("upgrade")`, `EVENT size`).
#[test]
fn cut_with_transient_lease_and_open_paste_sends_busy_and_sync_before_upgrade_events() {
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--snapshot-interval-ms",
        "0",
        "--input-buffer",
        "163840",
        "--status-min-interval-ms",
        "20",
        "--status-interval-ms",
        "20",
    ]);
    let mut w = Client::connect(&d.socket, "lessee-paster").unwrap();
    let mut upgrader = Client::connect(&d.socket, "upgrader").unwrap();
    let mut sf = d.client();
    for cli in [&mut w, &mut upgrader] {
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    }
    let w_conn = w.welcome.conn.unwrap();

    create(&mut w, "t", &["sh", "-c", "stty raw -echo; printf 'READY\\r\\n'; exec sleep 100"], 80, 24);
    let sw: SubscribeReply = w
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: Some(90),
            rows: Some(12),
            if_vacant: None,
            transient: Some(true),
            lease: None,
            viewport: None,
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }))
        .unwrap();
    let mut seen_w = Seen::default();
    read_until(&mut w, &mut seen_w, 5, |s| {
        plain(&viewer(90, 12, &s.bytes)).contains("READY") && s.events.contains(&Event::Writer { writer: None })
    });
    assert!(w.take_backlog().is_empty());
    follow(&mut sf, Some(20));

    // Chunk 1 fills `self.input`; chunk 2 stalls in `p.waiting` with a `sync` behind it.
    const HALF: usize = 128 * 1024;
    let _: WrittenReply = w
        .request(Op::Paste(Paste { handle: sw.handle, text: "A".repeat(HALF), allow_unsafe: None, more: Some(true) }))
        .unwrap();
    let f = w.next_frame().unwrap();
    assert!(matches!(
        serde_json::from_slice::<Event>(&f.payload).unwrap(),
        Event::Writer { writer: Some(ref wr) } if wr.conn == w_conn
    ));

    let paste_req = w
        .send_request(Op::Paste(Paste {
            handle: sw.handle,
            text: "B".repeat(HALF),
            allow_unsafe: None,
            more: Some(false),
        }))
        .unwrap();
    let sync_req = w.send_request(Op::Sync(HandleOnly { handle: sw.handle })).unwrap();
    let _: Empty = w.request(Op::Viewport(Viewport { handle: sw.handle, cols: 90, rows: 12 })).unwrap();
    assert!(w.take_backlog().is_empty(), "paste chunk 2 and sync must still be queued");
    loop {
        let (_, doc) = next_status(&mut sf);
        if doc.terminals.iter().any(|t| t.id == "t" && t.paste.as_ref().is_some_and(|p| p.idle_since.is_none())) {
            break;
        }
    }

    // Trigger a holder upgrade whose trial record passes (so `TermOp::Cut` runs) and whose final
    // record exits 1 (so `Resume` runs and `w` stays connected).
    let state = d.dir.join("trial-done");
    let wrapper = d.dir.join("fail-after-cut.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nexit 1\n",
            state.display(),
            state.display(),
            bin()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _: UpgradeReply = upgrader
        .request(Op::Upgrade(Upgrade { binary: Some(wrapper.display().to_string()), holder: Some(true) }))
        .unwrap();

    // `w` must see BUSY -> SyncReply -> EVENT role("upgrade") -> EVENT owner("upgrade") -> EVENT size(80x24).
    let f0 = w.next_frame().unwrap();
    let f1 = w.next_frame().unwrap();
    let f2 = w.next_frame().unwrap();
    let f3 = w.next_frame().unwrap();
    let f4 = w.next_frame().unwrap();
    assert_eq!(f0.ty, ty::REPLY, "paste BUSY reply must precede upgrade cut events");
    let head0: ReplyHead = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!((head0.req, head0.ok), (paste_req, false));
    let err0: ReplyErr = serde_json::from_slice(&f0.payload).unwrap();
    assert_eq!(err0.error.code, code::BUSY);

    assert_eq!(f1.ty, ty::REPLY, "queued SyncReply must follow BUSY and precede upgrade cut events");
    let head1: ReplyHead = serde_json::from_slice(&f1.payload).unwrap();
    assert_eq!((head1.req, head1.ok), (sync_req, true));

    assert_eq!(f2.ty, ty::EVENT, "EVENT role(upgrade) must follow SyncReply");
    assert_eq!(
        serde_json::from_slice::<Event>(&f2.payload).unwrap(),
        Event::Role { role: Role::Attach, reason: Some("upgrade".into()) }
    );
    assert_eq!(f3.ty, ty::EVENT, "EVENT owner(upgrade) must follow EVENT role");
    assert!(matches!(
        serde_json::from_slice::<Event>(&f3.payload).unwrap(),
        Event::Owner { owner: None, reason: Some(ref r), .. } if r == "upgrade"
    ));
    assert_eq!(f4.ty, ty::EVENT, "EVENT size(80x24) must follow EVENT owner");
    assert!(matches!(serde_json::from_slice::<Event>(&f4.payload).unwrap(), Event::Size { cols: 80, rows: 24, .. }));

    // Wait for `UpgradeFailed` so the daemon finishes resuming cleanly before drop.
    loop {
        let f = upgrader.next_frame().unwrap();
        if f.stream == 0
            && f.ty == ty::EVENT
            && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::UpgradeFailed { .. }))
        {
            break;
        }
    }
}
