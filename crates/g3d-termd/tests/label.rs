//! Terminal labels (protocol 1.13; PROTOCOL.md "`set_label`"): set, changed, cleared and cleaned;
//! carried by `list`, the status document and `terminals_follow` (`created`, `labeled`); kept across
//! a brain crash, an upgrade and a holder upgrade; and this brain's only (said in the log) under a
//! holder that predates hold 2.5. Each test runs its own daemon on a private socket.

mod common;
use common::*;
use g3d::{Client, ClientError, SetEvent};
use g3d_wire::frame::ty;
use g3d_wire::*;
use std::time::{Duration, Instant};

const SLEEPER: &[&str] = &["sh", "-c", "exec sleep 100"];

fn set_label(c: &mut Client, id: &str, label: &str) -> Result<SetLabelReply, ClientError> {
    c.request(Op::SetLabel(SetLabel { id: id.into(), label: label.into() }))
}

fn listed_label(c: &mut Client, id: &str) -> String {
    let l: ListReply = c.request(Op::List).unwrap();
    l.terminals.into_iter().find(|t| t.id == id).unwrap_or_else(|| panic!("no {id} in list")).label
}

fn status_label(c: &mut Client, id: &str) -> String {
    let st: StatusReply = c.request(Op::Status).unwrap();
    st.status.terminals.into_iter().find(|t| t.id == id).unwrap_or_else(|| panic!("no {id} in status")).label
}

fn change(c: &mut Client) -> TerminalChange {
    match c.next_set_event() {
        Ok(SetEvent::Change(ch)) => ch,
        other => panic!("expected a terminal change, got {other:?}"),
    }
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

/// A connection to the brain of generation `want`, once it serves.
fn reconnect_gen(d: &Daemon, want: u64) -> Client {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < until, "no brain of generation {want}\n{}", d.log());
        if let Ok(c) = Client::connect(&d.socket, "label-test")
            && c.welcome.generation == Some(want)
        {
            c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            return c;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_label_is_set_changed_cleared_and_cleaned() {
    let d = Daemon::start();
    let mut c = d.client();
    assert_eq!(c.welcome.proto, [1, 13]);
    assert!(c.welcome.features.iter().any(|f| f == "label"));
    create(&mut c, "t1", SLEEPER, 80, 24);
    assert_eq!(listed_label(&mut c, "t1"), "", "no label until one is set");

    let r = set_label(&mut c, "t1", "builder").unwrap();
    assert_eq!((r.id.as_str(), r.label.as_str()), ("t1", "builder"));
    assert_eq!(listed_label(&mut c, "t1"), "builder");
    assert_eq!(status_label(&mut c, "t1"), "builder");

    // Cleaned: controls and bidi characters stripped, trimmed; the reply says what was kept.
    let r = set_label(&mut c, "t1", "  re\x1b[31mview\u{202E}er\n ").unwrap();
    assert_eq!(r.label, "re[31mviewer");
    assert_eq!(listed_label(&mut c, "t1"), "re[31mviewer");
    // Clipped to 128 bytes on a character boundary.
    let r = set_label(&mut c, "t1", &"é".repeat(100)).unwrap();
    assert_eq!(r.label.len(), MAX_LABEL_BYTES);
    assert_eq!(r.label, "é".repeat(64));

    // `""` clears it, and so does a label that is nothing once cleaned.
    assert_eq!(set_label(&mut c, "t1", "").unwrap().label, "");
    assert_eq!(listed_label(&mut c, "t1"), "");
    set_label(&mut c, "t1", "x").unwrap();
    assert_eq!(set_label(&mut c, "t1", " \u{200B}\x07 ").unwrap().label, "");
    assert_eq!(status_label(&mut c, "t1"), "");

    // The id never changes; an unknown id is `no_terminal`.
    assert_eq!(set_label(&mut c, "nope", "x").unwrap_err().code(), Some(code::NO_TERMINAL));
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t1"]);

    // `create` with a label starts with it, cleaned; `adopt` keeps the live terminal's own.
    let mk = |id: &str, label: &str, adopt: bool| {
        Op::Create(Create {
            id: id.into(),
            argv: Some(SLEEPER.iter().map(|s| s.to_string()).collect()),
            cols: 80,
            rows: 24,
            label: Some(label.into()),
            if_exists: adopt.then_some(IfExists::Adopt),
            ..Default::default()
        })
    };
    let _: CreateReply = c.request(mk("t2", " agent\t", false)).unwrap();
    assert_eq!(listed_label(&mut c, "t2"), "agent");
    let r: CreateReply = c.request(mk("t2", "other", true)).unwrap();
    assert!(!r.created);
    assert_eq!(listed_label(&mut c, "t2"), "agent");
}

#[test]
fn followers_hear_each_label_change_once_before_the_reply() {
    let d = Daemon::start();
    let mut c = d.client();
    let mut f = d.client();
    assert!(f.terminals_follow().unwrap().is_empty());
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t1".into(),
            argv: Some(SLEEPER.iter().map(|s| s.to_string()).collect()),
            cols: 80,
            rows: 24,
            label: Some("first".into()),
            ..Default::default()
        }))
        .unwrap();
    let TerminalChange::Created(info) = change(&mut f) else { panic!("not created") };
    assert_eq!(info.label, "first", "created carries the label create gave");
    let handle = info.handle;

    set_label(&mut c, "t1", "second").unwrap();
    assert_eq!(change(&mut f), TerminalChange::Labeled { id: "t1".into(), handle, label: "second".into() });
    // The same label again changes nothing and tells no one.
    set_label(&mut c, "t1", "second").unwrap();
    set_label(&mut c, "t1", " second ").unwrap();
    quiet(&mut f, 300);
    set_label(&mut c, "t1", "").unwrap();
    assert_eq!(change(&mut f), TerminalChange::Labeled { id: "t1".into(), handle, label: String::new() });

    // A fresh set carries the label; a follower that sets it hears `labeled` before its reply.
    set_label(&mut c, "t1", "third").unwrap();
    assert!(matches!(change(&mut f), TerminalChange::Labeled { label, .. } if label == "third"));
    let set = f.terminals_follow().unwrap();
    assert_eq!(set[0].label, "third");
    let req = f.send_request(Op::SetLabel(SetLabel { id: "t1".into(), label: "fourth".into() })).unwrap();
    let mut order = Vec::new();
    while order.len() < 2 {
        let fr = f.next_frame().unwrap();
        match fr.ty {
            ty::EVENT => match serde_json::from_slice::<Event>(&fr.payload).unwrap() {
                Event::Terminal(TerminalChange::Labeled { label, .. }) => order.push(format!("labeled {label}")),
                ev => panic!("{ev:?}"),
            },
            ty::REPLY => {
                let r: SetLabelReply = serde_json::from_slice(&fr.payload).unwrap();
                let head: ReplyHead = serde_json::from_slice(&fr.payload).unwrap();
                assert!(head.ok && head.req == req);
                order.push(format!("reply {}", r.label));
            }
            other => panic!("frame {other:#x}"),
        }
    }
    assert_eq!(order, ["labeled fourth", "reply fourth"]);
}

#[test]
fn a_label_survives_a_crash_an_upgrade_and_a_holder_upgrade() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "30"]);
    let mut c = d.client();
    let gen1 = c.welcome.generation.unwrap();
    create(&mut c, "a", SLEEPER, 80, 24);
    create(&mut c, "b", SLEEPER, 80, 24);
    set_label(&mut c, "a", "builder").unwrap();
    // Set, then cleared: the holder keeps the clear too, not the label before it.
    set_label(&mut c, "b", "gone soon").unwrap();
    set_label(&mut c, "b", "").unwrap();

    // 1. A brain crash.
    let brain = c.welcome.pid.unwrap();
    drop(c);
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = reconnect_gen(&d, gen1 + 1);
    assert_eq!(listed_label(&mut c, "a"), "builder", "{}", d.log());
    assert_eq!(listed_label(&mut c, "b"), "");
    assert_eq!(status_label(&mut c, "a"), "builder");
    let mut f = d.client();
    assert_eq!(f.terminals_follow().unwrap().iter().find(|t| t.id == "a").unwrap().label, "builder");
    drop(f);

    // 2. A brain upgrade, after a change under the restored brain.
    set_label(&mut c, "b", "reviewer").unwrap();
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    drop(c);
    let mut c = reconnect_gen(&d, gen1 + 2);
    assert_eq!(listed_label(&mut c, "a"), "builder");
    assert_eq!(listed_label(&mut c, "b"), "reviewer");

    // 3. A holder upgrade (its record carries each terminal's meta).
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let _: UpgradeReply =
        c.request(Op::Upgrade(Upgrade { binary: Some(next.display().to_string()), holder: Some(true) })).unwrap();
    drop(c);
    let mut c = reconnect_gen(&d, gen1 + 3);
    let st: StatusReply = c.request(Op::Status).unwrap();
    assert_eq!(st.status.daemon.holder.upgrades, 1);
    assert_eq!(listed_label(&mut c, "a"), "builder");
    assert_eq!(listed_label(&mut c, "b"), "reviewer");
    assert!(!d.log().contains("unexpected \"meta\""), "{}", d.log());
}

/// Under a holder that predates hold 2.5 (one not yet upgraded with `--holder`) a label works for
/// this brain, says in the log that it is this brain's only, and is gone after a crash.
#[cfg(feature = "test-hooks")]
#[test]
fn under_an_older_holder_a_label_is_the_brains_only_and_says_so() {
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        cmd.env("G3D_TERMD_TEST_HOLD_2_3", "1");
    });
    let mut c = d.client();
    let gen1 = c.welcome.generation.unwrap();
    create(&mut c, "a", SLEEPER, 80, 24);
    assert_eq!(set_label(&mut c, "a", "builder").unwrap().label, "builder");
    assert_eq!(listed_label(&mut c, "a"), "builder");
    // Logged before the reply was queued.
    assert!(d.log().contains("terminal a: its label is this brain's only"), "{}", d.log());
    let brain = c.welcome.pid.unwrap();
    drop(c);
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = reconnect_gen(&d, gen1 + 1);
    assert_eq!(listed_label(&mut c, "a"), "");
}
