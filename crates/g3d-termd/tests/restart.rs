//! termd-ready gates for the holder/brain split (docs/DESIGN.md, "termd-ready gates"): a
//! brain crash under a flood, an upgrade under a flood, a brain that never returns, the
//! watchdog, and the holder's death. Each on a private daemon.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::frame;
use g3d_wire::*;
use std::time::{Duration, Instant};

fn pid_alive(pid: u32) -> bool {
    ps_field(pid, "stat").is_some_and(|s| !s.starts_with('Z'))
}

fn wait_until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill(pid: u32, sig: i32) {
    // SAFETY: signalling a process this test started (or its child).
    unsafe { libc::kill(pid as i32, sig) };
}

/// The numbers a `seq` printed, from terminal bytes: escape sequences, CRs and the spaces a
/// cursor left mid-row are not text, and an unterminated last line is not a line yet.
fn numbers(bytes: &[u8]) -> Vec<u64> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.pop();
    for line in lines {
        let mut clean = String::new();
        let mut esc = false;
        for ch in line.chars() {
            if esc {
                if ch.is_ascii_alphabetic() || ch == '~' {
                    esc = false;
                }
                continue;
            }
            match ch {
                '\x1b' => esc = true,
                '\r' => {}
                c => clean.push(c),
            }
        }
        let clean = clean.trim();
        if !clean.is_empty() && clean.bytes().all(|b| b.is_ascii_digit()) {
            out.push(clean.parse().unwrap());
        }
    }
    out
}

/// Whether `v` counts up by one from its first element.
fn consecutive(v: &[u64]) -> bool {
    v.windows(2).all(|w| w[1] == w[0] + 1)
}

fn capture(c: &mut Client, id: &str) -> String {
    let r: CaptureReply = c
        .request(Op::Capture(Capture {
            id: id.into(),
            format: Some(CaptureFormat::Vt),
            history_rows: Some(0),
            unwrap: None,
        }))
        .unwrap();
    r.text
}

/// A shell showing a marker, quiet afterwards (on its own connection, so none of its frames
/// reach the caller's).
fn idle_shell(d: &Daemon, id: &str, marker: &str) -> CreateReply {
    let c = &mut d.client();
    let r = create(c, id, &["sh"], 60, 8);
    let s = subscribe(c, id, Role::Attach, None);
    c.input(s.handle, format!("printf '\\033[1;32m{marker}\\033[0m\\n'\r").as_bytes()).unwrap();
    let mut seen = Seen::default();
    read_until(c, &mut seen, 10, |s| contains(&s.output, format!("{marker}\x1b[0m").as_bytes()));
    let _: Empty = c.request(Op::Unsubscribe(HandleOnly { handle: s.handle })).unwrap();
    r
}

/// Narrow so the whole flood fits in the history (about 100 B a row at 10 columns): the
/// terminal's own scrollback is the record of what termd read.
const FLOOD_COLS: u16 = 10;
const FLOOD_HISTORY: u64 = 64 << 20;
const FLOOD_ARGS: [&str; 4] = ["--idle-exit", "0", "--max-scrollback", "67108864"];

fn flood_terminal(c: &mut Client, id: &str) -> CreateReply {
    c.request(Op::Create(Create {
        id: id.into(),
        argv: Some(vec!["sh".into()]),
        cols: FLOOD_COLS,
        rows: 5,
        scrollback_bytes: Some(FLOOD_HISTORY),
        ..Default::default()
    }))
    .unwrap()
}

/// The flood's last line has arrived, in a repaint or as output: on a busy machine the program
/// finishes before the test is back on the new brain, and nothing more is written after that.
fn flood_done(s: &Seen) -> bool {
    tail_contains(&s.bytes, b"FLOOD-2-DONE")
}

/// The flood's lines as the terminal holds them (history and screen): the longest run counting
/// up from 1, and the longest run counting up to 300000. Between them is what termd never read
/// into its emulator (at most one partial line besides).
fn flood_history(c: &mut Client, id: &str) -> (Vec<u64>, Vec<u64>) {
    let r: CaptureReply = c
        .request(Op::Capture(Capture {
            id: id.into(),
            format: Some(CaptureFormat::Plain),
            history_rows: Some(400_000),
            unwrap: Some(true),
        }))
        .unwrap();
    let all = numbers(r.text.as_bytes());
    let start = all
        .iter()
        .position(|&n| n == 1)
        .unwrap_or_else(|| panic!("line 1 is not in the history: {:?}", &r.text[..r.text.len().min(300)]));
    let all = &all[start..];
    let mut pre = 1;
    while pre < all.len() && all[pre] == all[pre - 1] + 1 {
        pre += 1;
    }
    let mut post = all.len() - 1;
    while post > 0 && all[post] == all[post - 1] + 1 {
        post -= 1;
    }
    (all[..pre].to_vec(), all[post..].to_vec())
}

#[test]
fn brain_crash_under_a_flood_keeps_every_shell_and_restores_screens() {
    let mut args = FLOOD_ARGS.to_vec();
    args.extend(["--snapshot-interval-ms", "300"]);
    let d = Daemon::start_with(&args);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain1 = c.welcome.pid.unwrap();
    let quiet = idle_shell(&d, "quiet", "QUIET-MARKER");
    let before_quiet = capture(&mut c, "quiet");
    let flood = flood_terminal(&mut c, "flood");
    let s = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    // Let the quiet terminal's snapshot land (interval 300 ms) before the crash.
    std::thread::sleep(Duration::from_millis(800));
    c.input(s.handle, b"seq 1 300000; echo FLOOD-$((1+1))-DONE\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 30, |s| s.output.len() > 300_000);
    // Stop reading: the blocking owner holds the program back, and a snapshot lands mid-flood.
    std::thread::sleep(Duration::from_millis(800));
    let at = seen.output.len();
    read_until(&mut c, &mut seen, 30, |s| s.output.len() > at + 1_500_000);
    kill(brain1, libc::SIGKILL);
    let until = Instant::now() + Duration::from_secs(10);
    while let Ok(f) = c.next_frame() {
        seen.take(&f);
        assert!(Instant::now() < until, "the connection outlived its brain");
    }
    let end_before = seen.next_seq.unwrap();
    assert!(pid_alive(flood.pid) && pid_alive(quiet.pid), "a shell died with the brain");
    let pre = numbers(&seen.output);
    assert!(pre.len() > 1000 && pre[0] == 1 && consecutive(&pre), "before the crash: lines in order from 1");

    // Same namespace, a new brain; the terminals and their handles are still there.
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2));
    assert_ne!(c.welcome.pid, Some(brain1));
    let l: ListReply = c.request(Op::List).unwrap();
    let ids: Vec<(&str, u32, u32)> = l.terminals.iter().map(|t| (t.id.as_str(), t.handle, t.pid)).collect();
    assert!(
        ids.contains(&("flood", flood.handle, flood.pid)) && ids.contains(&("quiet", quiet.handle, quiet.pid)),
        "{ids:?}"
    );

    // The quiet terminal had been snapshotted since its last output: it comes back exactly.
    assert_eq!(capture(&mut c, "quiet"), before_quiet, "the quiet screen came back exactly");

    // seq never repeats: the flood continues at or past where this subscriber stopped.
    let s2 = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    assert!(s2.seq >= end_before, "seq repeated: resubscribed at {} after {end_before}", s2.seq);
    let mut after = Seen::default();
    read_until(&mut c, &mut after, 60, flood_done);
    assert!(after.gaps.is_empty(), "gaps after the restart: {:?}", after.gaps);

    // The terminal's own record: every line up to the last snapshot, every line after the high-
    // water mark, and between them exactly the bytes the brain says it never saw.
    let (head, tail) = flood_history(&mut c, "flood");
    assert_eq!(*tail.last().unwrap(), 300000);
    let log = d.log();
    assert!(log.contains("brain CRASHED"), "the holder says so: {log}");
    // "terminal flood: restored from a snapshot at seq B; the last brain read to seq H: N B unseen"
    let line = log
        .lines()
        .find(|l| l.contains("terminal flood: restored from a snapshot at seq"))
        .unwrap_or_else(|| panic!("{log}"));
    let nums: Vec<u64> =
        line.split(|c: char| !c.is_ascii_digit()).filter(|w| !w.is_empty()).map(|w| w.parse().unwrap()).collect();
    let (bseq, hw, unseen) = (nums[nums.len() - 3], nums[nums.len() - 2], nums[nums.len() - 1]);
    assert_eq!(hw - bseq, unseen);
    // Where the flood starts in seq: the subscriber's stream before the crash knows.
    let first = seen.output.windows(9).position(|w| w == b"1\r\n2\r\n3\r\n").expect("the flood's start");
    let flood_start = s.seq + first as u64;
    // The line holding a seq position, and how far into it: read off that stream, line by line.
    // The lines are not all "digits, CR, LF": macOS's tty writes a line's CR twice when its output
    // queue fills between the CR and the LF (`564\r\r\n`; a plain reader that falls behind sees
    // it too), and under a held-back flood that is a dozen bytes by the snapshot, two lines'
    // worth of seq. Past the stream's end (what the brain read and never sent) the lines are
    // taken as plain: at most a line or two, in the direction that asks less of `tail` below.
    let flood = &seen.output[first..];
    let line_at = |seq: u64| -> (u64, u64) {
        let want = (seq - flood_start) as usize;
        let (mut off, mut n) = (0usize, 1u64);
        loop {
            let len = match flood.get(off..).and_then(|rest| rest.iter().position(|&b| b == b'\n')) {
                Some(p) => p + 1,
                None => n.to_string().len() + 2,
            };
            if want < off + len {
                return (n, (want - off) as u64);
            }
            off += len;
            n += 1;
        }
    };
    let (lb, ob) = line_at(bseq);
    let (lh, oh) = line_at(hw);
    eprintln!(
        "crash: snapshot at line {lb}+{ob}, high-water at line {lh}+{oh}; history {}..{} | {}..",
        head[0],
        head.last().unwrap(),
        tail[0]
    );
    // Every line before the snapshot's is whole, and every line after the high-water's.
    // The line the snapshot cut through is whole only when the cut fell after its digits and the
    // resumed bytes start a line; a cut line merges with the first resumed fragment otherwise.
    let h = *head.last().unwrap();
    assert!(
        h == lb - 1 || (h == lb && ob > 0),
        "the history keeps every line up to the snapshot (line {lb}+{ob}), not {h}"
    );
    // The mark may overstate by one read's worth (a kill between marking and reading): then
    // the next brain reads those bytes, and more lines are kept than the report counts. It
    // never understates: every line after the mark arrives.
    let want_tail = if ob == 0 && oh == 0 { lh } else { lh + 1 };
    assert!(
        tail[0] <= want_tail,
        "every line after the high-water mark (line {lh}+{oh}) arrives; the history resumes at {}",
        tail[0]
    );
    let screen = capture(&mut c, "flood");
    assert!(screen.contains("FLOOD-2-"), "{screen}");
}

/// A terminal restored from an older snapshot saves a new one of what it now shows, even while
/// quiet: the next crash restores that (exact), and the loss is reported once, not at every crash.
#[test]
fn a_terminal_restored_from_a_snapshot_snapshots_again() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--snapshot-interval-ms", "1500"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "cat", &["cat"], 40, 5);
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, b"first\n").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| tail_contains(&s.output, b"first\r\nfirst"));
    // Its snapshot lands (1.5 s), then more output and a crash before the next one.
    std::thread::sleep(Duration::from_millis(2000));
    c.input(s.handle, b"second\n").unwrap();
    read_until(&mut c, &mut seen, 10, |s| tail_contains(&s.output, b"second\r\nsecond"));
    kill(c.welcome.pid.unwrap(), libc::SIGKILL);
    let mut c = d.reconnect(&instance);
    let st: StatusReply = c.request(Op::Status).unwrap();
    let t = st.status.terminals.iter().find(|t| t.id == "cat").unwrap();
    assert_eq!(t.restored.as_deref(), Some("snapshot"));
    assert!(st.status.daemon.brain.last_start.unseen > 0);
    // The loss is the terminal's own, too (its only terminal: the namespace's total).
    assert_eq!(t.unseen, Some(st.status.daemon.brain.last_start.unseen));
    // Quiet now; past an interval the restored screen is saved, so the next crash loses nothing.
    std::thread::sleep(Duration::from_millis(2500));
    kill(c.welcome.pid.unwrap(), libc::SIGKILL);
    let mut c = d.reconnect(&instance);
    let st: StatusReply = c.request(Op::Status).unwrap();
    let t = st.status.terminals.iter().find(|t| t.id == "cat").unwrap();
    assert_eq!(t.restored.as_deref(), Some("exact"), "the stale snapshot was restored again\n{}", d.log());
    assert_eq!(st.status.daemon.brain.last_start.unseen, 0);
    assert_eq!(t.unseen, Some(0));
    assert_eq!(d.log().matches("terminal cat: restored from a snapshot").count(), 1, "{}", d.log());
}

#[test]
fn upgrade_under_a_flood_loses_no_byte() {
    let d = Daemon::start_with(&FLOOD_ARGS);
    // A rebuilt binary is a different file at another path.
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain1 = c.welcome.pid.unwrap();
    idle_shell(&d, "quiet", "QUIET-MARKER");
    let before_quiet = capture(&mut c, "quiet");
    flood_terminal(&mut c, "flood");
    let s = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    c.input(s.handle, b"seq 1 300000; echo FLOOD-$((1+1))-DONE\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 30, |s| s.output.len() > 400_000);

    let mut asker = d.client();
    let r: UpgradeReply =
        asker.request(Op::Upgrade(Upgrade { binary: Some(next.display().to_string()), holder: None })).unwrap();
    assert_eq!(r.generation, 1);
    // Every frame up to the cut, then ERROR restart.
    let err = loop {
        match c.next_frame() {
            Ok(f) => seen.take(&f),
            Err(e) => break e,
        }
    };
    assert_eq!(err.code(), Some(code::RESTART), "{err}");
    assert_eq!(asker.next_frame().unwrap_err().code(), Some(code::RESTART));
    assert!(seen.gaps.is_empty());
    let cut = seen.next_seq.unwrap();

    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2));
    assert_ne!(c.welcome.pid, Some(brain1));
    assert!(!pid_alive(brain1), "the old brain exited");
    let log = d.log();
    assert!(log.contains("restored 2 terminal(s): 2 exact") && log.contains("(generation 2) serves"), "{log}");
    // The new brain read on from the cut while nobody subscribed; we join at its seq.
    let s2 = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    assert!(s2.seq >= cut);
    let mut after = Seen::default();
    read_until(&mut c, &mut after, 60, flood_done);
    assert!(after.gaps.is_empty(), "no byte skipped after the upgrade: {:?}", after.gaps);
    // The terminal's own record holds every line, across the handoff.
    let (head, tail) = flood_history(&mut c, "flood");
    assert_eq!((head.len(), tail.len()), (300000, 300000), "every line of the flood, in order, across the upgrade");
    assert_eq!(capture(&mut c, "quiet"), before_quiet, "the same screen");
}

#[test]
fn a_failed_upgrade_leaves_the_running_brain_serving() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "2"]);
    let mut c = d.client();
    let brain1 = c.welcome.pid.unwrap();
    create(&mut c, "a", &["cat"], 40, 5);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    let dies = d.dir.join("dies.sh");
    let hangs = d.dir.join("hangs.sh");
    std::fs::write(&dies, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::write(&hangs, "#!/bin/sh\nexec sleep 100\n").unwrap();
    for p in [&dies, &hangs] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (bin, why) in [(&dies, "exited"), (&hangs, "not ready")] {
        let _: UpgradeReply =
            c.request(Op::Upgrade(Upgrade { binary: Some(bin.display().to_string()), holder: None })).unwrap();
        let mut seen = Seen::default();
        let mut failed = None;
        let until = Instant::now() + Duration::from_secs(15);
        while failed.is_none() {
            assert!(Instant::now() < until, "no upgrade_failed");
            let f = c.next_frame().unwrap();
            if f.stream == 0 && f.ty == frame::ty::EVENT {
                if let Ok(Event::UpgradeFailed { message }) = serde_json::from_slice(&f.payload) {
                    failed = Some(message);
                }
            } else {
                seen.take(&f);
            }
        }
        let msg = failed.unwrap();
        assert!(msg.contains(why), "{msg}");
        // The same brain, the same connection, the terminal still answers.
        c.input(s.handle, b"still here\r").unwrap();
        read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
    }
    assert!(pid_alive(brain1));
    assert_eq!(d.client().welcome.generation, Some(1));
    // A binary that isn't one is refused at once.
    let e = c
        .request::<UpgradeReply>(Op::Upgrade(Upgrade { binary: Some("/nonexistent".into()), holder: None }))
        .unwrap_err();
    assert_eq!(e.code(), Some(code::BAD_REQUEST));
}

#[cfg(feature = "test-hooks")]
#[test]
fn an_upgrade_to_another_engine_hands_over_by_repaint() {
    let d = Daemon::start_env(&["--idle-exit", "0"], &[("G3D_TERMD_TEST_ENGINE_FILE", "engine")]);
    let file = d.dir.join("engine");
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let r = idle_shell(&d, "quiet", "VT-MARKER");
    let before = capture(&mut c, "quiet");
    std::fs::write(&file, "some-other-engine/9.9").unwrap();
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade::default())).unwrap();
    let err = loop {
        if let Err(e) = c.next_frame() {
            break e;
        }
    };
    assert_eq!(err.code(), Some(code::RESTART), "{err}");
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2));
    assert_eq!(capture(&mut c, "quiet"), before, "the VT handoff reproduces the screen");
    assert!(d.log().contains("VT repaints (another engine)"), "{}", d.log());
    // The program is the same one, and it still answers.
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals[0].pid, r.pid);
    let s = subscribe(&mut c, "quiet", Role::Attach, None);
    c.input(s.handle, b"echo again-$((2+2))\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"again-4"));
}

/// The candidate dies after the running brain was told to commit: the brain hands over and
/// exits, as told, and the next brain restores every terminal exactly from the handoff. The log
/// says that, not "upgrade FAILED; the running brain carries on" nor "exited without a handoff".
#[cfg(feature = "test-hooks")]
#[test]
fn a_candidate_that_dies_after_the_commit_leaves_a_handoff_to_restore() {
    let d = Daemon::start_env(
        &["--idle-exit", "0"],
        &[
            ("G3D_TERMD_TEST_CANDIDATE_DIES_FILE", "candidate-dies"),
            ("G3D_TERMD_TEST_COMMIT_ENTERED_FILE", "commit-entered.fifo"),
            ("G3D_TERMD_TEST_COMMIT_HOLD_FILE", "commit-hold.fifo"),
        ],
    );
    std::fs::write(d.dir.join("candidate-dies"), "").unwrap();
    let mut gate = CommitGate::new(&d.dir);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "cat", &["cat"], 40, 5);
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, b"handed\n").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| tail_contains(&s.output, b"handed\r\nhanded"));
    // Hold the committing brain on the FIFO seam so the candidate's death (100 ms after ready)
    // deterministically lands between commit and the old brain's exit.
    let mut u = d.client();
    let _: UpgradeReply = u.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    gate.wait_entered(15);
    wait_until(15, "candidate death after commit", || d.log().contains("after the running brain committed"));
    gate.release();
    let mut n = d.reconnect(&instance);
    wait_until(15, "a brain after the upgrade", || {
        n = d.reconnect(&instance);
        n.welcome.generation > Some(1)
    });
    let st: StatusReply = n.request(Op::Status).unwrap();
    let log = d.log();
    assert!(log.contains("died") && log.contains("after the running brain committed"), "{log}");
    assert!(log.contains("handed over and exited"), "{log}");
    assert!(!log.contains("upgrade FAILED"), "{log}");
    assert!(!log.contains("exited without a handoff"), "{log}");
    let t = st.status.terminals.iter().find(|t| t.id == "cat").unwrap();
    assert_eq!(t.restored.as_deref(), Some("exact"), "{log}");
    assert_eq!(st.status.daemon.brain.last_start.reason, "crash");
    drop(c);
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_brain_that_never_returns_leaves_the_shells_frozen_and_says_so() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "3",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", "brain-fails")],
    );
    let fail = d.dir.join("brain-fails");
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain1 = c.welcome.pid.unwrap();
    let t = create(&mut c, "a", &["sh"], 40, 5);
    std::fs::write(&fail, "").unwrap();
    kill(brain1, libc::SIGKILL);
    drop(c);
    // Every restart exits at once: past the burst the brain is failed, and the holder answers.
    let mut refusal = None;
    wait_until(15, "brain_failed", || match Client::connect(&d.socket, "test") {
        Err(e) if e.code() == Some(code::BRAIN_FAILED) => {
            refusal = Some(e.to_string());
            true
        }
        _ => false,
    });
    let msg = refusal.unwrap();
    assert!(msg.contains(&format!("holder pid {}", d.pid())) && msg.contains("SIGHUP"), "{msg}");
    // A client that follows the handshake (connect, HELLO, read) while the holder has already
    // answered: its HELLO lands and its read finds the ERROR, never EPIPE (a lingering close).
    for _ in 0..3 {
        use std::io::{Read, Write};
        let mut raw = std::os::unix::net::UnixStream::connect(&d.socket).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let hello = Hello { proto: PROTO, client: "doc-client".into() };
        raw.write_all(&g3d_wire::frame::encode_json(g3d_wire::frame::ty::HELLO, 0, &hello))
            .expect("HELLO to a failed namespace's holder failed: it closed before reading");
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        raw.read_to_end(&mut got).unwrap();
        let mut dec = FrameDecoder::default();
        dec.feed(&got);
        let f = dec.next_frame().unwrap().expect("no frame before the close");
        assert_eq!(f.ty, g3d_wire::frame::ty::ERROR);
        let e: WireError = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(e.code, code::BRAIN_FAILED, "{}", e.message);
    }
    // The reference client says why too, however late it writes.
    let e = Client::connect(&d.socket, "test").err().expect("a failed brain answered WELCOME");
    assert_eq!(e.code(), Some(code::BRAIN_FAILED), "{e}");
    assert!(pid_alive(t.pid), "the shell is alive while no brain runs");
    assert!(d.log().contains("brain FAILED"), "{}", d.log());
    // A fixed brain, and SIGHUP: it comes back at once, with the terminal.
    std::fs::remove_file(&fail).unwrap();
    kill(d.pid(), libc::SIGHUP);
    let mut c = d.reconnect(&instance);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|x| (x.id.as_str(), x.pid)).collect::<Vec<_>>(), vec![("a", t.pid)]);
    // The episode is on record once it is over: when the brain was failed, and an error saying so.
    let st: StatusReply = c.request(Op::Status).unwrap();
    let ls = &st.status.daemon.brain.last_start;
    assert!(ls.failed_at.is_some_and(|f| f <= ls.at), "{ls:?}");
    assert!(st.status.errors.iter().any(|e| e.code == "brain_failed"), "{:?}", st.status.errors);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    c.input(s.handle, b"echo back-$((5*5))\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"back-25"));
}

#[cfg(feature = "test-hooks")]
#[test]
fn the_watchdog_aborts_a_silent_brain() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--brain-watchdog", "2"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain1 = c.welcome.pid.unwrap();
    let t = create(&mut c, "a", &["cat"], 40, 5);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    c.input(s.handle, owner_hook(b"wedge")).unwrap();
    wait_until(15, "the watchdog to end the silent brain", || !pid_alive(brain1));
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2));
    assert!(pid_alive(t.pid));
    let log = d.log();
    assert!(log.contains("watchdog: brain pid") && log.contains("killed by the watchdog"), "{log}");
    let s = subscribe(&mut c, "a", Role::Attach, None);
    c.input(s.handle, b"after\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"after\r\nafter"));
}

/// A `stop` whose `exit_namespace` the holder reads only after it has reaped the brain (the hook
/// leaves it in the link's socket, as a loaded machine's single wakeup with both does): the
/// namespace leaves, as `stop` asks, and is not restarted as after a crash.
#[cfg(feature = "test-hooks")]
#[test]
fn a_stop_read_after_the_brains_exit_still_ends_the_namespace() {
    let mut d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        cmd.env("G3D_TERMD_TEST_REAP_FIRST", "exit_namespace");
    });
    let mut c = d.client();
    let t = create(&mut c, "a", &["sh", "-c", "exec sleep 100"], 40, 5);
    let mut f = d.client();
    assert_eq!(f.terminals_follow().unwrap().len(), 1);
    let _: Empty = c.request(Op::Stop).unwrap();
    loop {
        match f.next_set_event().unwrap() {
            g3d::SetEvent::Change(_) => {}
            g3d::SetEvent::Leaving { exit_reason } => {
                assert_eq!(exit_reason.as_deref(), Some(exit_reason::STOP));
                break;
            }
            g3d::SetEvent::Lagged => panic!("a follower of one terminal lagged"),
        }
    }
    // The holder stays the daemon's child until it has exited: a failure here leaves it to the
    // daemon's drop, which ends it.
    wait_until(10, "the holder to exit after stop", || d.child.as_mut().unwrap().try_wait().unwrap().is_some());
    d.child = None;
    let log = d.log();
    assert!(log.contains("\"exit_namespace\" stays unread until it is reaped"), "the hook never fired:\n{log}");
    assert!(!log.contains("brain CRASHED") && !log.contains("generation 2"), "stop was taken for a crash:\n{log}");
    assert!(log.contains("exited: stop"), "{log}");
    assert!(!d.socket.exists());
    wait_until(5, "the terminal's program to end", || !pid_alive(t.pid));
}

/// A write-side `EPIPE` on the hold link (`Peer::lost`) right before the holder reaps a stopping
/// brain must not stop `read_last_words` from draining `exit_namespace` buffered in the socketpair.
///
/// Reproduces the race deterministically with zero sleeps: a leftover child sits ahead of the
/// generation-2 brain in the holder's child list; pausing the holder while both the leftover and
/// the stopping brain exit forces `reap()` to process the leftover's exit first (`leftover_gone`
/// -> `EPIPE` -> `Peer::lost`), then reap the brain and drain its buffered `exit_namespace`.
#[cfg(all(target_os = "linux", feature = "test-hooks"))]
#[test]
fn a_stop_after_write_epipe_still_reads_exit_namespace_and_ends_the_namespace() {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    fn open_pidfd(pid: u32) -> Option<OwnedFd> {
        // SAFETY: pidfd_open(2) on a process started by this test or its private daemon.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) } as libc::c_int;
        // SAFETY: non-negative return is a fresh fd owned exclusively here.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn wait_pidfd(fd: Option<OwnedFd>, timeout_ms: i32, what: &str) {
        let fd = fd.expect("pidfd_open failed");
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            // SAFETY: poll(2) on one valid pollfd outliving the call.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            assert_eq!(rc, 1, "timed out waiting for {what}");
            return;
        }
    }

    struct ResumeOnDrop(Option<u32>);
    impl Drop for ResumeOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                kill(pid, libc::SIGCONT);
            }
        }
    }

    // Short `--idle-exit 2` so even if the bug regresses (gen-3 restart), the holder exits on
    // idle rather than hanging until the test runner kills it, failing the assertions below.
    let mut d = Daemon::start_with(&["--idle-exit", "2", "--brain-restart-delay-ms", "50"]);
    let holder_pid = d.pid();
    let fifo = d.dir.join("go");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) on a NUL-terminated path in our private scratch directory.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let mut f1 = d.client();
    assert!(f1.terminals_follow().unwrap().is_empty());
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain1 = c.welcome.pid.unwrap();

    // Terminal's main shell exits at once, leaving its background reader (ignoring SIGHUP so
    // session-leader exit doesn't kill it) as a holder leftover, reparented to the holder via
    // PR_SET_CHILD_SUBREAPER before brain2 is forked.
    let script = format!("trap '' HUP; (read _ < '{}') </dev/null >/dev/null 2>&1 & exit 0", fifo.display());
    create(&mut c, "t", &["sh", "-c", &script], 40, 5);
    loop {
        if let g3d::SetEvent::Change(TerminalChange::Closed { id, .. }) = f1.next_set_event().unwrap()
            && id == "t"
        {
            break;
        }
    }
    drop(f1);

    // Replace brain1 with brain2 so the leftover child precedes brain2 in waitpid(-1) order.
    let brain1_exit = open_pidfd(brain1);
    kill(brain1, libc::SIGKILL);
    wait_pidfd(brain1_exit, 5_000, "brain1 to exit");
    drop(c);

    // The holder keeps the listening socket open across brain restarts; connect blocks on the
    // backlog until brain2 accepts and answers WELCOME.
    let mut c2 = Client::connect(&d.socket, "test").unwrap();
    c2.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(c2.welcome.instance.as_deref(), Some(instance.as_str()));
    assert_eq!(c2.welcome.generation, Some(2));
    let brain2 = c2.welcome.pid.unwrap();

    let st: StatusReply = c2.request(Op::Status).unwrap();
    assert!(st.status.terminals.is_empty(), "t already exited");
    assert_eq!(st.status.daemon.leftovers.len(), 1, "expected leftover process: {:?}", st.status.daemon.leftovers);
    let leftover_exits: Vec<OwnedFd> =
        st.status.daemon.leftovers[0].processes.iter().filter_map(|p| open_pidfd(p.pid)).collect();
    assert!(!leftover_exits.is_empty(), "leftover process must be running before fifo write");

    let mut f2 = d.client();
    assert!(f2.terminals_follow().unwrap().is_empty());
    let brain2_exit = open_pidfd(brain2);
    let holder_exit = open_pidfd(holder_pid);

    // Pause holder so leftover exit + brain2 stop/exit both complete before holder reaps either.
    kill(holder_pid, libc::SIGSTOP);
    let mut paused = ResumeOnDrop(Some(holder_pid));

    // Unblock the leftover and wait until it has exited (zombie queued to the paused holder).
    std::fs::OpenOptions::new().write(true).open(&fifo).unwrap().write_all(b"go\n").unwrap();
    for fd in leftover_exits {
        wait_pidfd(Some(fd), 5_000, "leftover process to exit");
    }

    // Stop the namespace: zero live terminals, so brain2 replies, sends `exit_namespace`, and
    // exits immediately (closing its end of the hold socketpair so holder writes get EPIPE).
    let _: Empty = c2.request(Op::Stop).unwrap();
    loop {
        if let g3d::SetEvent::Leaving { exit_reason } = f2.next_set_event().unwrap() {
            assert_eq!(exit_reason.as_deref(), Some(exit_reason::STOP));
            break;
        }
    }
    wait_pidfd(brain2_exit, 5_000, "brain2 to exit");

    // Resume holder: reap() reaps the leftover first -> queues `leftover_gone` -> EPIPE ->
    // `Peer::lost`, then reaps brain2 -> `read_last_words` must still drain `exit_namespace`.
    kill(holder_pid, libc::SIGCONT);
    paused.0 = None;

    wait_pidfd(holder_exit, 10_000, "holder to exit after stop");
    d.child.as_mut().unwrap().wait().unwrap();
    d.child = None;

    let log = d.log();
    assert!(
        log.contains("sending \"leftover_gone\": its end of the link is gone"),
        "expected write-side EPIPE before brain2 reap:\n{log}"
    );
    assert!(
        !log.contains(&format!("brain CRASHED: pid {brain2}")) && !log.contains("generation 3"),
        "stop after write EPIPE was mistaken for a crash:\n{log}"
    );
    assert!(log.contains("exited: stop"), "expected clean stop exit:\n{log}");
    assert!(!d.socket.exists(), "socket must be removed on stop");
}

/// An upgrade's candidate that says `ready` and dies, the holder reading the `ready` only after it
/// has reaped the candidate (the hook leaves it in the socket): a dead candidate is never
/// committed to. The upgrade fails, and the running brain serves on with its terminal.
#[cfg(feature = "test-hooks")]
#[test]
fn a_dead_candidates_ready_read_after_its_reap_commits_nothing() {
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, dir| {
        cmd.env("G3D_TERMD_TEST_REAP_FIRST", "ready");
        cmd.env("G3D_TERMD_TEST_CANDIDATE_DIES_FILE", dir.join("candidate-dies"));
        std::fs::write(dir.join("candidate-dies"), "").unwrap();
    });
    let mut c = d.client();
    let brain1 = c.welcome.pid.unwrap();
    create(&mut c, "a", &["cat"], 40, 5);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    let mut seen = Seen::default();
    let mut failed = None;
    let until = Instant::now() + Duration::from_secs(15);
    while failed.is_none() {
        assert!(Instant::now() < until, "no upgrade_failed:\n{}", d.log());
        let f = c.next_frame().unwrap();
        if f.stream == 0 && f.ty == frame::ty::EVENT {
            if let Ok(Event::UpgradeFailed { message }) = serde_json::from_slice(&f.payload) {
                failed = Some(message);
            }
        } else {
            seen.take(&f);
        }
    }
    let msg = failed.unwrap();
    assert!(msg.contains("the candidate exited"), "{msg}");
    // The same brain, the same connection, the terminal still answers.
    c.input(s.handle, b"still here\r").unwrap();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
    assert!(pid_alive(brain1));
    assert_eq!(d.client().welcome.generation, Some(1));
    let log = d.log();
    assert!(log.contains("\"ready\" stays unread until it is reaped"), "the hook never fired:\n{log}");
    assert!(log.contains("said \"ready\" and exited before it was read; not acted on"), "{log}");
    assert!(!log.contains("the running brain hands over") && !log.contains("CRASHED"), "{log}");
}

#[cfg(feature = "test-hooks")]
fn owner_hook(name: &[u8]) -> &'static [u8] {
    match name {
        b"wedge" => b"\x00g3d-termd-test-wedge\x00",
        _ => unreachable!(),
    }
}

#[test]
fn the_holders_death_ends_every_shell_loudly() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let brain = c.welcome.pid.unwrap();
    let a = create(&mut c, "a", &["sh"], 40, 5);
    let b = create(&mut c, "b", &["sleep", "100"], 40, 5);
    let mut holder = d.child.take().unwrap();
    holder.kill().unwrap(); // SIGKILL: no cleanup runs
    holder.wait().unwrap();
    // Every PTY master closes: the brain's with the brain, the holder's with the holder.
    wait_until(5, "the brain to leave", || !pid_alive(brain));
    wait_until(5, "the shells to hang up", || !pid_alive(a.pid) && !pid_alive(b.pid));
    assert!(c.next_frame().is_err(), "clients are dropped");
    let e = Client::connect(&d.socket, "test").err().expect("nothing listens");
    assert!(
        matches!(&e, g3d::ClientError::Io(io) if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound)),
        "{e}"
    );
    assert!(d.log().contains("the holder closed the link"), "the brain says why it left: {}", d.log());
}

/// A daemon for the hold link's send tests: terminals saved every 100 ms, `env` its hooks.
#[cfg(feature = "test-hooks")]
fn link_daemon(env: &'static [(&'static str, &'static str)], extra: &[&str]) -> Daemon {
    let mut args = vec!["--idle-exit", "0", "--snapshot-interval-ms", "100"];
    args.extend_from_slice(extra);
    Daemon::start_cmd(&args, move |cmd, _| {
        for (k, v) in env {
            cmd.env(k, v);
        }
    })
}

/// `cat` terminals with output, each with a saved screen (so a brain's start is handed each with
/// its PTY and its saved screens), then the brain killed: the next one starts from the holder.
#[cfg(feature = "test-hooks")]
fn saved_cats_then_crash(d: &Daemon, ids: &[&str]) -> (String, Vec<CreateReply>) {
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let ts: Vec<CreateReply> =
        ids.iter().map(|id| create(&mut c, id, &["sh", "-c", "seq 1 50; exec cat"], 40, 5)).collect();
    wait_until(15, "every terminal's screen saved", || {
        let st: StatusReply = c.request(Op::Status).unwrap();
        ids.iter().all(|id| st.status.terminals.iter().any(|t| t.id == *id && t.saved_seq.is_some_and(|s| s > 0)))
    });
    kill(brain, libc::SIGKILL);
    (instance, ts)
}

/// The terminal answers: typed text comes back from `cat`.
#[cfg(feature = "test-hooks")]
fn answers(c: &mut Client, id: &str) {
    let s = subscribe(c, id, Role::Attach, None);
    c.input(s.handle, b"still here\r").unwrap();
    let mut seen = Seen::default();
    read_until(c, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
}

/// A send with fds that the link says is full with `EMSGSIZE` (macOS does, while the peer hasn't
/// read enough: `link::is_full`) waits for room and goes, both ways: the holder's to a starting
/// brain (welcome, each terminal) and the brain's to the holder (saved screens). Taken for a
/// broken link, it stopped a handover midway and every brain after it waited for the rest.
#[cfg(feature = "test-hooks")]
#[test]
fn a_link_full_with_emsgsize_waits_for_room_both_ways() {
    let d = link_daemon(&[("G3D_TERMD_TEST_SEND_FULL", "4")], &[]);
    let (instance, ts) = saved_cats_then_crash(&d, &["a", "b", "c"]);
    let mut c = d.reconnect(&instance);
    wait_until(15, "the next brain", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(2)
    });
    let st: StatusReply = c.request(Op::Status).unwrap();
    assert_eq!(st.status.terminals.len(), 3);
    let log = d.log();
    assert!(!log.contains("refused") && !log.contains("dropping its link"), "{log}");
    assert!(log.contains("restored 3 terminal(s)") && !log.contains("3 blank"), "{log}");
    for (t, id) in ts.iter().zip(["a", "b", "c"]) {
        assert!(pid_alive(t.pid));
        answers(&mut c, id);
    }
}

/// A terminal the link refuses with its saved screens goes with its PTY alone: the brain starts
/// it blank and it serves on.
#[cfg(feature = "test-hooks")]
#[test]
fn a_terminal_refused_with_its_saved_screens_goes_with_its_pty_alone() {
    let d = link_daemon(&[("G3D_TERMD_TEST_SEND_REFUSE", "term:1")], &[]);
    let (instance, _) = saved_cats_then_crash(&d, &["a", "b"]);
    let mut c = d.reconnect(&instance);
    wait_until(15, "the next brain", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(2)
    });
    let log = d.log();
    assert!(log.contains("terminal a with its PTY and") && log.contains("sending it with its PTY alone"), "{log}");
    assert!(log.contains("restored 2 terminal(s): 0 exact, 0 from snapshots, 2 blank"), "{log}");
    answers(&mut c, "a");
    answers(&mut c, "b");
}

/// A terminal the link refuses even with its PTY alone is no terminal a brain may go without:
/// the brain is killed at once and the refusal said, each restart the same, so the namespace is
/// `brain_failed` in seconds (it says so, the shells live on in the holder), never a brain
/// serving short of a terminal the holder counts as its.
#[cfg(feature = "test-hooks")]
#[test]
fn a_terminal_refused_with_its_pty_alone_fails_the_brain_and_keeps_the_shells() {
    let d = link_daemon(
        &[("G3D_TERMD_TEST_SEND_REFUSE", "term:0")],
        &["--brain-start-burst", "3", "--brain-restart-delay-ms", "50", "--brain-failed-backoff", "600"],
    );
    let (_, ts) = saved_cats_then_crash(&d, &["a", "b"]);
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );
    let log = d.log();
    assert!(log.contains("terminal a was refused even with its PTY alone") && log.contains("killing it"), "{log}");
    assert!(!log.contains("watchdog"), "{log}");
    assert!(ts.iter().all(|t| pid_alive(t.pid)), "the programs run on in the holder");
}

/// What a brain can't start without (its welcome) refused by the link: the brain is killed at
/// once and the refusal said, so the restarts count to `brain_failed` in seconds, where a brain
/// left waiting met only the watchdog, 30 s at a time, forever.
#[cfg(feature = "test-hooks")]
#[test]
fn a_refused_welcome_kills_the_brain_at_once_and_says_why() {
    let d = link_daemon(
        &[("G3D_TERMD_TEST_SEND_REFUSE", "welcome:1")],
        &["--brain-start-burst", "3", "--brain-restart-delay-ms", "50", "--brain-failed-backoff", "600"],
    );
    let t0 = Instant::now();
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );
    assert!(t0.elapsed() < Duration::from_secs(10));
    let log = d.log();
    assert!(log.contains("sending \"welcome\" with 2 fd(s) was refused") && log.contains("killing it"), "{log}");
    assert!(!log.contains("watchdog"), "{log}");
}

/// An upgrade's candidate is handed every terminal or none: one the link refuses (even alone)
/// kills the candidate, the upgrade aborts, and the running brain, which has every terminal,
/// serves on. A candidate that went without it would commit with a terminal missing.
#[cfg(feature = "test-hooks")]
#[test]
fn a_terminal_refused_to_an_upgrades_candidate_aborts_the_upgrade() {
    let d = link_daemon(&[("G3D_TERMD_TEST_SEND_REFUSE", "term:0")], &[]);
    let mut c = d.client();
    let brain1 = c.welcome.pid.unwrap();
    for id in ["a", "b"] {
        create(&mut c, id, &["sh", "-c", "seq 1 50; exec cat"], 40, 5);
    }
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    let mut failed = None;
    let until = Instant::now() + Duration::from_secs(15);
    while failed.is_none() {
        assert!(Instant::now() < until, "no upgrade_failed:\n{}", d.log());
        let f = c.next_frame().unwrap();
        if f.stream == 0
            && f.ty == frame::ty::EVENT
            && let Ok(Event::UpgradeFailed { message }) = serde_json::from_slice(&f.payload)
        {
            failed = Some(message);
        }
    }
    let msg = failed.unwrap();
    assert!(msg.contains("the candidate exited"), "{msg}");
    let log = d.log();
    assert!(log.contains("to the upgrade's candidate was refused"), "{log}");
    assert!(!log.contains("goes without it") && !log.contains("serves; pid"), "{log}");
    assert!(pid_alive(brain1));
    let mut n = d.client();
    assert_eq!(n.welcome.generation, Some(1));
    answers(&mut n, "a");
    answers(&mut n, "b");
}

/// End-to-end snapshot restore test (`V1`/`V2`): after a SIGKILL brain crash restores a terminal
/// from its saved `G3DSNAP1` snapshot, `ESC[2J ESC[H AFTER` erases the pre-restore screen cleanly
/// (never leaving stale text like `"AFTER-before-restore"`) and subsequent `Op::Resize` succeeds.
#[test]
fn restored_snapshot_obeys_erase_and_resize_end_to_end() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--snapshot-interval-ms", "100"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "stty raw -echo; echo hello-before-restore; exec cat"], 40, 5);
    wait_until(15, "screen saved", || {
        let st: StatusReply = c.request(Op::Status).unwrap();
        capture(&mut c, "t").contains("hello-before-restore")
            && st.status.terminals.iter().any(|t| t.id == "t" && t.saved_seq.is_some_and(|s| s > 0))
    });
    // Wait one snapshot interval after the output settled so the snapshot covers the final seq.
    std::thread::sleep(Duration::from_millis(250));
    kill(c.welcome.pid.unwrap(), libc::SIGKILL);
    c = d.reconnect(&instance);
    let st: StatusReply = c.request(Op::Status).unwrap();
    let t = st.status.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(t.restored.as_deref(), Some("exact"), "expected exact snapshot restore: {t:?}");

    let s = subscribe(&mut c, "t", Role::Own, None);
    c.input(s.handle, b"\x1b[2J\x1b[HAFTER").unwrap();
    wait_until(10, "AFTER shown", || capture(&mut c, "t").contains("AFTER"));
    let cap = capture(&mut c, "t");
    assert_eq!(cap.trim(), "AFTER", "ESC[2J after snapshot restore left stale text: {cap:?}");

    // Resizing the restored terminal after output must not panic or close it (V2).
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 24, rows: 8 })).unwrap();
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 60, rows: 6 })).unwrap();
    c.input(s.handle, b"-OK").unwrap();
    wait_until(10, "AFTER-OK shown after resize", || capture(&mut c, "t").contains("AFTER-OK"));
}
