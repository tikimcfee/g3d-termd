//! The holder replacing itself (`g3d upgrade --holder`, DESIGN.md "Upgrading the holder"): an
//! exec in place, keeping its pid and every fd, so no shell notices. Gated as the brain's upgrade
//! is: under a flood, a candidate that fails, one that refuses the record, and repeated upgrades
//! with the holder's fds and RSS flat. Each on a private daemon.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::frame;
use g3d_wire::*;
use std::time::{Duration, Instant};

fn alive(pid: u32) -> bool {
    ps_field(pid, "stat").is_some_and(|s| !s.starts_with('Z'))
}

fn wait_until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn holder_upgrade(binary: &std::path::Path) -> Op {
    Op::Upgrade(Upgrade { binary: Some(binary.display().to_string()), holder: Some(true) })
}

fn status(c: &mut Client) -> Status {
    c.request::<StatusReply>(Op::Status).unwrap().status
}

/// What a process's parent and controlling terminal are (`ps`): a shell that noticed nothing has
/// both as they were.
fn parent_and_tty(pid: u32) -> (String, String) {
    (ps_field(pid, "ppid").unwrap_or_default(), ps_field(pid, "tty").unwrap_or_default())
}

/// The holder's open fds.
fn fds(pid: u32) -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir(format!("/proc/{pid}/fd")).map(|d| d.count()).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let o = std::process::Command::new("lsof").args(["-p", &pid.to_string()]).output().unwrap();
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| l.split_whitespace().nth(3).is_some_and(|f| f.starts_with(char::is_numeric)))
            .count()
    }
}

/// A shell that writes `HUP` into `file` if it is ever hung up, then idles.
fn hup_watcher(c: &mut Client, id: &str, file: &std::path::Path) -> CreateReply {
    let script = format!("trap 'echo HUP > {}' HUP; echo WATCHING; while :; do sleep 1; done", file.display());
    create(c, id, &["sh", "-c", &script], 40, 5)
}

#[test]
fn a_holder_upgrade_under_a_flood_loses_no_byte_and_no_shell_notices() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--max-scrollback", "67108864"]);
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let f: CreateReply = c
        .request(Op::Create(Create {
            id: "flood".into(),
            argv: Some(vec!["sh".into()]),
            cols: 10,
            rows: 5,
            scrollback_bytes: Some(64 << 20),
            ..Default::default()
        }))
        .unwrap();
    let before = [(w.pid, parent_and_tty(w.pid)), (f.pid, parent_and_tty(f.pid))];
    assert_eq!(before[0].1.0.trim(), holder.to_string(), "the holder is the shells' parent");
    let s = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    c.input(s.handle, b"seq 1 300000; echo FLOOD-$((1+1))-DONE\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 30, |s| s.output.len() > 400_000);

    let mut asker = d.client();
    let r: UpgradeReply = asker.request(holder_upgrade(&next)).unwrap();
    assert_eq!(r.generation, 1);
    let err = loop {
        match c.next_frame() {
            Ok(f) => seen.take(&f),
            Err(e) => break e,
        }
    };
    assert_eq!(err.code(), Some(code::RESTART), "{err}");
    assert!(seen.gaps.is_empty());
    let cut = seen.next_seq.unwrap();

    let mut c = d.reconnect(&instance);
    wait_until(15, "the new holder's brain", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(2)
    });
    assert_eq!(c.welcome.holder.as_ref().map(|h| h.pid), Some(holder), "the same holder pid: an exec in place");
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.upgrades, 1);
    assert_eq!(st.daemon.brain.last_start.reason, "upgrade");
    assert_eq!(st.daemon.brain.last_start.restored.exact, 2, "every terminal back exact\n{}", d.log());
    let log = d.log();
    assert!(log.contains("holder resumed from") && log.contains("re-execs into"), "{log}");
    // No shell noticed: the same pids, the same parent, the same terminal, no hangup.
    for (pid, pt) in &before {
        assert!(alive(*pid));
        assert_eq!(&parent_and_tty(*pid), pt);
    }
    // The flood runs on from the cut, every byte of it in the terminal's history.
    let s2 = c.request::<SubscribeReply>(sub_req("flood", Mode::Raw, Role::Own, Some(Flow::Block), None)).unwrap();
    assert!(s2.seq >= cut);
    let mut after = Seen::default();
    read_until(&mut c, &mut after, 60, |s| tail_contains(&s.output, b"FLOOD-2-DONE"));
    assert!(after.gaps.is_empty(), "{:?}", after.gaps);
    let r: CaptureReply = c
        .request(Op::Capture(Capture {
            id: "flood".into(),
            format: Some(CaptureFormat::Plain),
            history_rows: Some(400_000),
            unwrap: Some(true),
        }))
        .unwrap();
    let lines: Vec<u64> = r.text.lines().filter_map(|l| l.trim().parse().ok()).collect();
    let from = lines.iter().position(|&n| n == 1).expect("line 1 in the history");
    assert_eq!(lines[from..].len(), 300000, "every line of the flood, across the holder's upgrade");
    assert!(lines[from..].windows(2).all(|w| w[1] == w[0] + 1), "in order");
    assert!(!hup.exists(), "a shell was hung up");
    // A terminal made by the new holder works, and the old ones still take input.
    let t = create(&mut c, "new", &["cat"], 40, 5);
    assert!(alive(t.pid));
}

#[test]
fn failed_holder_candidates_leave_the_holder_serving() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--upgrade-deadline", "2"]);
    let mut c = d.client();
    let (holder, brain) = (d.pid(), c.welcome.pid.unwrap());
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    create(&mut c, "a", &["cat"], 40, 5);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    let dies = d.dir.join("dies.sh");
    let hangs = d.dir.join("hangs.sh");
    std::fs::write(&dies, "#!/bin/sh\necho 'not a holder' >&2\nexit 3\n").unwrap();
    std::fs::write(&hangs, "#!/bin/sh\nexec sleep 100\n").unwrap();
    for p in [&dies, &hangs] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (bin, why) in [(&dies, "not a holder"), (&hangs, "not ready")] {
        let _: UpgradeReply = c.request(holder_upgrade(bin)).unwrap();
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
        // The same holder, the same brain, the same connection, and the terminal still answers.
        c.input(s.handle, b"still here\r").unwrap();
        read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
    }
    assert!(alive(holder) && alive(brain) && alive(w.pid));
    assert_eq!(d.client().welcome.generation, Some(1));
    assert_eq!(status(&mut c).daemon.holder.upgrades, 0);
    assert!(!hup.exists());
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_candidate_that_reads_another_record_format_is_refused() {
    let d = Daemon::start_env(&["--idle-exit", "0"], &[("G3D_TERMD_TEST_RECORD_MAJOR_FILE", "next-major")]);
    std::fs::write(d.dir.join("next-major"), "").unwrap();
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let mut c = d.client();
    let r = create(&mut c, "a", &["cat"], 40, 5);
    let _: UpgradeReply = c.request(holder_upgrade(&next)).unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    let msg = loop {
        assert!(Instant::now() < until, "no upgrade_failed");
        let f = c.next_frame().unwrap();
        if f.stream == 0
            && f.ty == frame::ty::EVENT
            && let Ok(Event::UpgradeFailed { message }) = serde_json::from_slice(&f.payload)
        {
            break message;
        }
    };
    let want = format!(
        "holder record format {}.{}; this build reads 2.x",
        g3d_hold::record::FORMAT[0],
        g3d_hold::record::FORMAT[1]
    );
    assert!(msg.contains(&want), "{msg}");
    assert!(alive(r.pid));
    assert_eq!(status(&mut c).daemon.holder.upgrades, 0);
    assert_eq!(c.welcome.generation, Some(1));
}

#[test]
fn repeated_holder_upgrades_keep_its_fds_and_memory_flat() {
    let d = Daemon::start();
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let a = create(&mut c, "a", &["cat"], 40, 5);
    let b = create(&mut c, "b", &["sh"], 40, 5);
    drop(c);
    let mut counts = Vec::new();
    for n in 1..=6u64 {
        let mut c = d.reconnect(&instance);
        let was = c.welcome.generation.unwrap();
        let _: UpgradeReply = c.request(holder_upgrade(&next)).unwrap();
        wait_until(15, "the next holder's brain", || {
            d.reconnect(&instance).welcome.generation.is_some_and(|g| g > was)
        });
        let st = status(&mut d.reconnect(&instance));
        assert_eq!(st.daemon.holder.upgrades, n);
        assert_eq!(st.daemon.holder.pid, holder);
        counts.push((fds(holder), rss_kb(holder)));
    }
    assert!(alive(a.pid) && alive(b.pid));
    // The first upgrade gives the store its handoff blobs; from then on nothing grows.
    let (f1, r1) = counts[1];
    for &(f, r) in &counts[2..] {
        assert_eq!(f, f1, "the holder's fds: {counts:?}");
        assert!(r <= r1 + 512, "the holder's RSS grew: {counts:?}");
    }
}

/// In a systemd user service (cgroup mode) the holder keeps its leaf and the terminals theirs
/// across the exec, and a close after it still ends the whole tree.
#[test]
fn a_holder_upgrade_in_its_service_keeps_every_tree() {
    let user_manager = std::process::Command::new("systemctl")
        .args(["--user", "show", "--property=Version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !user_manager {
        eprintln!("no systemd user manager answers: cgroup mode is not tested here");
        return;
    }
    let mut d = Daemon::start_daemonized(&["--idle-exit", "0"]);
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let script = "setsid sh -c 'trap \"\" HUP TERM; exec sleep 1881' & echo READY; exec sleep 1882";
    let t = create(&mut c, "t", &["sh", "-c", script], 40, 5);
    wait_until(10, "the tree", || status(&mut c).terminals.first().and_then(|t| t.processes) == Some(2));
    let _: UpgradeReply = c.request(holder_upgrade(&next)).unwrap();
    let mut c = d.reconnect(&instance);
    wait_until(15, "the new holder's brain", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(2)
    });
    let st = status(&mut c);
    assert_eq!((st.daemon.holder.pid, st.daemon.holder.upgrades), (holder, 1));
    assert_eq!(st.daemon.trees.as_ref().map(|t| t.mode.as_str()), Some("cgroup"));
    assert_eq!(st.terminals[0].processes, Some(2), "the tree, across the exec");
    let cg = std::fs::read_to_string(format!("/proc/{holder}/cgroup")).unwrap();
    assert!(cg.trim_end().ends_with("/holder"), "the holder in its leaf: {cg}");
    let away: Vec<u32> = {
        let ps = std::process::Command::new("ps").args(["-eo", "pid=,args="]).output().unwrap();
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| l.contains("sleep 188") && !l.contains("sh -c"))
            .filter_map(|l| l.split_whitespace().next()?.parse().ok())
            .collect()
    };
    assert_eq!(away.len(), 2);
    let _: Empty = c.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
    wait_until(5, "the whole tree to end", || away.iter().all(|&p| !alive(p)) && !alive(t.pid));
    let _: Empty = c.request(Op::Stop).unwrap();
    d.detached = None;
}

/// Waits for the test's holder (its child) to exit, up to `secs`; whether it did.
fn holder_exits(d: &mut Daemon, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    let child = d.child.as_mut().unwrap();
    while Instant::now() < until {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[cfg(feature = "test-hooks")]
#[test]
fn sigterm_during_a_holder_upgrades_commit_ends_the_namespace() {
    let mut d = Daemon::start_env(
        &["--idle-exit", "0"],
        &[
            ("G3D_TERMD_TEST_COMMIT_ENTERED_FILE", "commit-entered.fifo"),
            ("G3D_TERMD_TEST_COMMIT_HOLD_FILE", "commit-hold.fifo"),
        ],
    );
    let mut gate = CommitGate::new(&d.dir);
    let mut c = d.client();
    let holder = d.pid();
    let a = create(&mut c, "a", &["sleep", "1791"], 40, 5);
    create(&mut c, "b", &["cat"], 40, 5);
    let next = d.dir.join("g3d-termd-next");
    std::fs::copy(bin(), &next).unwrap();
    let _: UpgradeReply = c.request(holder_upgrade(&next)).unwrap();
    // Hold the committing brain on the FIFO seam so SIGTERM lands deterministically before re-exec.
    gate.wait_entered(15);
    // SAFETY: SIGTERM to the holder this test started.
    unsafe { libc::kill(holder as i32, libc::SIGTERM) };
    let ended = holder_exits(&mut d, 8);
    let log = d.log();
    assert!(ended, "the holder serves on after SIGTERM: {log}");
    assert!(!log.contains("handed over; the holder"), "the holder re-exec'd after SIGTERM: {log}");
    assert!(!log.contains("did not shut down in time"), "{log}");
    assert!(!d.socket.exists(), "the namespace's socket is gone");
    wait_until(5, "the terminals to end with the namespace", || !alive(a.pid));
}

#[test]
fn sigterm_during_a_holder_upgrades_record_check_aborts_it_and_ends_the_namespace() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let holder = d.pid();
    let a = create(&mut c, "a", &["sleep", "1792"], 40, 5);
    create(&mut c, "b", &["cat"], 40, 5);
    // A new binary whose second record check (the final record's) takes 2 s: SIGTERM lands in it.
    let slow = d.dir.join("slow-check.sh");
    let mark = d.dir.join("checked-once");
    std::fs::write(
        &slow,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' --check-holder-record '*)\n  if [ -e '{m}' ]; then sleep 2; else : > '{m}'; fi;;\nesac\nexec '{b}' \"$@\"\n",
            m = mark.display(),
            b = bin()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _: UpgradeReply = c.request(holder_upgrade(&slow)).unwrap();
    wait_until(15, "the final record's check", || d.log().contains("reads the final record"));
    std::thread::sleep(Duration::from_millis(300));
    let at = Instant::now();
    // SAFETY: SIGTERM to the holder this test started.
    unsafe { libc::kill(holder as i32, libc::SIGTERM) };
    let ended = holder_exits(&mut d, 8);
    let log = d.log();
    assert!(ended, "the holder serves on after SIGTERM: {log}");
    assert!(at.elapsed() < Duration::from_secs(3), "the namespace took {:?} to end: {log}", at.elapsed());
    assert!(!log.contains("did not shut down in time"), "{log}");
    assert!(log.contains("SIGTERM: the namespace is ending"), "the upgrade was aborted: {log}");
    wait_until(5, "the terminals to end with the namespace", || !alive(a.pid));
}

#[cfg(feature = "test-hooks")]
fn start_from_exe(
    exe: &std::path::Path,
    dir: std::path::PathBuf,
    args: &[&str],
    env: &[(&str, &std::path::Path)],
) -> Daemon {
    let socket = dir.join("termd-test.sock");
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--socket")
        .arg(&socket)
        .args(["--env-source", "daemon", "--config"])
        .arg(dir.join("termd.toml"))
        .args(args)
        .env("G3D_TERMD_TEST_HOOKS", "1")
        .stdin(std::process::Stdio::null())
        .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap());
    for (k, v) in env {
        cmd.env(k, v);
    }
    // Retry briefly on ETXTBSY: in parallel Rust tests, a sibling thread's fork() can transiently
    // hold a newly copied executable's writable fd open until its child calls execve().
    let mut child = None;
    for attempt in 0..20 {
        match cmd.spawn() {
            Ok(c) => {
                child = Some(c);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 19 => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("spawn {}: {e}", exe.display()),
        }
    }
    let child = child.expect("spawned");
    let d = Daemon { dir, socket, child: Some(child), detached: None };
    wait_until(5, "daemon socket", || std::os::unix::net::UnixStream::connect(&d.socket).is_ok());
    d
}

/// Rescue signal (`SIGUSR1`) on a holder whose brain is failed: runs the trial record check,
/// re-execs in place keeping the holder's pid and every shell, and restores from snapshots.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_reexecs_a_failed_holder_keeping_every_shell() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--snapshot-interval-ms",
            "100",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", "fail")],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let cat = create(&mut c, "cat", &["sh", "-c", "echo SAVED-SCREEN; exec cat"], 40, 5);
    let before = [(w.pid, parent_and_tty(w.pid)), (cat.pid, parent_and_tty(cat.pid))];
    wait_until(10, "snapshot saved", || {
        status(&mut c).terminals.iter().any(|t| t.id == "cat" && t.saved_seq.is_some_and(|s| s > 0))
    });
    drop(c);

    // Trigger brain_failed while the shells keep running.
    std::fs::write(d.dir.join("fail"), "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );
    let info = g3d::start::check_holder_rescue(&d.socket).expect("holder advertises rescue");
    assert_eq!(info.pid, holder as i32);
    assert_eq!(info.upgrades, 0);

    // Fix the failure condition, then send SIGUSR1 to rescue-re-exec the holder in place.
    std::fs::remove_file(d.dir.join("fail")).unwrap();
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };

    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.holder.as_ref().map(|h| h.pid), Some(holder), "same holder pid across rescue");
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.upgrades, 1);
    assert_eq!(st.daemon.brain.last_start.reason, "crash");
    assert!(st.errors.iter().any(|e| e.code == "brain_crash"), "rescue should open brain_crash: {:?}", st.errors);
    for (pid, pt) in &before {
        assert!(alive(*pid));
        assert_eq!(&parent_and_tty(*pid), pt);
    }
    assert!(!hup.exists(), "a shell was hung up during rescue");
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, b"after-rescue\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"after-rescue\r\nafter-rescue"));
    let log = d.log();
    assert!(log.contains("SIGUSR1: rescue re-exec") && log.contains("holder resumed (rescue)"), "{log}");
}

/// Rescue signal (`SIGUSR1`) when the current brain is wedged in startup (never answered `alive`):
/// the first wedged brain is refused while `unserved_failures == 0` (the watchdog ends it); once
/// an unserving brain has died (`unserved_failures > 0`), `SIGUSR1` immediately kills and reaps
/// the next wedged brain, runs the trial check, and re-execs in place keeping every shell.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_reexecs_past_a_wedged_unserving_brain() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--snapshot-interval-ms",
            "100",
            "--brain-watchdog",
            "2",
            "--brain-restart-delay-ms",
            "50",
        ],
        &[("G3D_TERMD_TEST_BRAIN_HANG_FILE", "hang")],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain1 = c.welcome.pid.unwrap();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let before = parent_and_tty(w.pid);
    drop(c);

    // Make gen 2 wedge before serving (`served == false`), just like a stuck handover.
    std::fs::write(d.dir.join("hang"), "").unwrap();
    unsafe { libc::kill(brain1 as i32, libc::SIGKILL) };
    wait_until(10, "wedged brain gen 2", || d.log().contains("this brain hangs before serving"));
    assert!(
        Client::connect_timeout(&d.socket, "probe", Duration::from_millis(250)).is_err(),
        "wedged brain should not answer WELCOME"
    );

    // Before any unserved failure, SIGUSR1 refuses so a slow-starting healthy brain is not killed.
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "starting refusal logged", || d.log().contains("is starting; if it is wedged, the watchdog ends it"));

    // Wait for the watchdog to end gen 2 (unserved_failures -> 1) and for gen 3 to wedge too.
    wait_until(15, "watchdog ends gen 2 and gen 3 wedges", || {
        let log = d.log();
        log.contains("watchdog: brain pid") && log.matches("this brain hangs before serving").count() >= 2
    });
    // Remove the hang file: gen 3 stays parked forever until rescue kills it, while gen 4 after
    // rescue will start cleanly.
    std::fs::remove_file(d.dir.join("hang")).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.holder.as_ref().map(|h| h.pid), Some(holder));
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.upgrades, 1);
    assert_eq!(st.daemon.brain.last_start.reason, "crash");
    assert!(st.daemon.brain.restarts.watchdog >= 1, "watchdog kill counted: {:?}", st.daemon.brain.restarts);
    assert!(st.daemon.brain.restarts.crash >= 2, "killed brains counted: {:?}", st.daemon.brain.restarts);
    assert!(st.errors.iter().any(|e| e.code == "brain_crash"), "rescue should open brain_crash: {:?}", st.errors);
    assert!(alive(w.pid) && parent_and_tty(w.pid) == before && !hup.exists());
    let log = d.log();
    assert!(log.contains("has not answered alive (after 1 unserved failure(s), 1 watchdog kill(s))"), "{log}");
    assert!(log.contains("holder resumed (rescue)"), "{log}");
}

/// A healthy brain that is merely slow to restore terminals (with `unserved_failures == 0`) must
/// not be killed by `SIGUSR1`; when the watchdog is off, the refusal tells the operator which pid
/// to kill by hand.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_refuses_a_starting_brain_before_any_unserved_failure() {
    let d = Daemon::start_env(
        &["--idle-exit", "0", "--brain-watchdog", "0"],
        &[("G3D_TERMD_TEST_BRAIN_HANG_FILE", "hang")],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain1 = c.welcome.pid.unwrap();
    let cat = create(&mut c, "cat", &["cat"], 40, 5);
    drop(c);

    // Pause gen 2 for 1200 ms before serving with watchdog disabled.
    std::fs::write(d.dir.join("hang"), "1200").unwrap();
    unsafe { libc::kill(brain1 as i32, libc::SIGKILL) };
    wait_until(10, "slow-starting brain gen 2", || d.log().contains("pauses 1200 ms before serving"));
    std::fs::remove_file(d.dir.join("hang")).unwrap();

    // SIGUSR1 while starting (unserved_failures == 0) must be refused without killing gen 2.
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "starting refusal logged", || {
        let log = d.log();
        log.contains("is starting (watchdog is off)") && log.contains("kill pid")
    });

    let mut c = d.reconnect(&instance);
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.upgrades, 0, "holder must not have re-exec'd");
    assert_eq!(c.welcome.generation, Some(2), "gen 2 finished starting instead of being killed");
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, b"grace-kept\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"grace-kept\r\ngrace-kept"));
    assert!(alive(cat.pid));
}

/// Back-to-back `SIGUSR1`s must rescue only once (never triggering a second rescue after resume).
#[cfg(feature = "test-hooks")]
#[test]
fn back_to_back_sigusr1_rescues_only_once() {
    let d = Daemon::start_env(
        &[
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", "fail")],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let a = create(&mut c, "a", &["cat"], 40, 5);
    drop(c);

    std::fs::write(d.dir.join("fail"), "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );
    std::fs::remove_file(d.dir.join("fail")).unwrap();

    // Send multiple SIGUSR1s rapidly, including across the exec boundary.
    unsafe {
        libc::kill(holder as i32, libc::SIGUSR1);
        libc::kill(holder as i32, libc::SIGUSR1);
    }
    wait_until(10, "rescue exec logged", || d.log().contains("rescue: the holder"));
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };

    let mut c = d.reconnect(&instance);
    // Give any stray signal time to act if it were going to.
    std::thread::sleep(Duration::from_millis(200));
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 1, "duplicate SIGUSR1 must not rescue twice: {}", d.log());
    assert!(alive(a.pid));
}

/// `SIGUSR1` while a normal holder upgrade is already running is ignored; the upgrade finishes.
#[test]
fn rescue_ignored_during_running_holder_upgrade() {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let a = create(&mut c, "a", &["cat"], 40, 5);
    let slow = d.dir.join("slow-trial.sh");
    let mark = d.dir.join("trial-done");
    std::fs::write(
        &slow,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' --check-holder-record '*)\n  if [ ! -e '{m}' ]; then : > '{m}'; sleep 1; fi;;\nesac\nexec '{b}' \"$@\"\n",
            m = mark.display(),
            b = bin()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _: UpgradeReply = c.request(holder_upgrade(&slow)).unwrap();
    wait_until(10, "trial check running", || d.log().contains("reads the trial record"));
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "rescue ignored logged", || d.log().contains("SIGUSR1: an upgrade is already running; ignored"));
    drop(c);

    let mut c = d.reconnect(&instance);
    wait_until(15, "the new holder's brain", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(2)
    });
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 1);
    assert_eq!(st.daemon.brain.last_start.reason, "upgrade");
    assert!(alive(a.pid));
}

/// `SIGTERM` during rescue's `--check-holder-record` aborts the rescue and ends the namespace at
/// once (without waiting out the check).
#[cfg(feature = "test-hooks")]
#[test]
fn sigterm_during_rescue_check_aborts_rescue_and_ends_namespace() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rescue-term-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let exe = dir.join("g3d-termd-live");
    std::fs::copy(bin(), &exe).unwrap();
    let fail = dir.join("fail");
    let mut d = start_from_exe(
        &exe,
        dir.clone(),
        &[
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", &fail)],
    );
    let mut c = d.client();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let a = create(&mut c, "a", &["sleep", "1794"], 40, 5);
    drop(c);

    std::fs::write(&fail, "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );

    // Replace exe with a wrapper whose record check sleeps 5 s.
    let slow = dir.join("g3d-termd-slow");
    std::fs::write(
        &slow,
        format!("#!/bin/sh\ncase \" $* \" in *' --check-holder-record '*) sleep 5;; esac\nexec '{}' \"$@\"\n", bin()),
    )
    .unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&slow, &exe).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(10, "rescue trial check running", || {
        let log = d.log();
        log.contains("rescue:") && log.contains("reads the trial record")
    });
    std::thread::sleep(Duration::from_millis(200));
    let at = Instant::now();
    unsafe { libc::kill(holder as i32, libc::SIGTERM) };
    let ended = holder_exits(&mut d, 8);
    let log = d.log();
    assert!(ended, "holder survived SIGTERM during rescue check: {log}");
    assert!(at.elapsed() < Duration::from_secs(3), "took {:?} to exit: {log}", at.elapsed());
    assert!(log.contains("rescue aborted: SIGTERM: the namespace is ending"), "{log}");
    assert!(!d.socket.exists(), "socket must be removed");
    wait_until(5, "terminal ended", || !alive(a.pid));
}

/// An external process holding a shared `fcntl` read lock on `<socket>.holder` during a holder
/// re-exec must never hang `resume()`: advertising is skipped immediately (no retry/sleep) with a
/// log line and the holder serves every shell.
#[test]
fn external_shared_lock_on_holder_file_does_not_hang_resume() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let a = create(&mut c, "a", &["cat"], 40, 5);

    // Delay --holder-resume briefly so the helper thread reliably acquires F_RDLCK as soon as
    // execv closes the old holder's FD_CLOEXEC `.holder` descriptor.
    let slow_resume = d.dir.join("slow-resume.sh");
    std::fs::write(
        &slow_resume,
        format!("#!/bin/sh\ncase \" $* \" in *' --holder-resume '*) sleep 0.3;; esac\nexec '{}' \"$@\"\n", bin()),
    )
    .unwrap();
    std::fs::set_permissions(&slow_resume, std::fs::Permissions::from_mode(0o755)).unwrap();

    let info_path = std::path::PathBuf::from(format!("{}.holder", d.socket.display()));
    assert!(info_path.exists(), ".holder advertisement should exist before upgrade");
    let (acq_tx, acq_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let locker = std::thread::spawn(move || {
        let f = std::fs::File::open(&info_path).unwrap();
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_RDLCK as libc::c_short;
        fl.l_whence = libc::SEEK_SET as libc::c_short;
        #[cfg(target_os = "linux")]
        const SETLKW: libc::c_int = libc::F_OFD_SETLKW;
        #[cfg(not(target_os = "linux"))]
        const SETLKW: libc::c_int = libc::F_SETLKW;
        // Blocks until execv closes the old holder's F_WRLCK, then holds F_RDLCK across resume().
        let rc = unsafe { libc::fcntl(f.as_raw_fd(), SETLKW, &fl) };
        assert_eq!(rc, 0, "fcntl F_RDLCK failed: {}", std::io::Error::last_os_error());
        let _ = acq_tx.send(());
        let _ = rel_rx.recv();
        drop(f);
    });
    std::thread::sleep(Duration::from_millis(50));

    let _: UpgradeReply = c.request(holder_upgrade(&slow_resume)).unwrap();
    drop(c);
    acq_rx.recv_timeout(Duration::from_secs(10)).expect("helper acquired F_RDLCK during execv");

    // Holder must NOT hang waiting for F_WRLCK; it must serve promptly.
    let mut c = d.reconnect(&instance);
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 1);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    c.input(s.handle, b"unblocked\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"unblocked\r\nunblocked"));
    assert!(alive(a.pid));
    assert!(
        d.log().contains("rescue signal will not be advertised"),
        "expected skipped advertisement log: {}",
        d.log()
    );
    assert!(
        g3d::start::check_holder_rescue(&d.socket).is_err(),
        "unadvertised holder must not pass check_holder_rescue"
    );

    let _ = rel_tx.send(());
    locker.join().unwrap();
}

/// A brain that sends `alive` and then wedges before serving a full watchdog period (killed by the
/// watchdog with `!served_clean`) stays rescuable via `watchdog_kills` even after the next brain's
/// first `alive`, until a brain serves cleanly past the watchdog and clears `watchdog_kills`.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_reexecs_past_a_served_then_wedged_watchdog_loop() {
    const WEDGE_INPUT: &[u8] = b"\x00g3d-termd-test-wedge\x00";
    let d = Daemon::start_with(&["--idle-exit", "0", "--brain-watchdog", "4", "--brain-restart-delay-ms", "50"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain1 = c.welcome.pid.unwrap();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let cat = create(&mut c, "cat", &["cat"], 40, 5);
    let before = [(w.pid, parent_and_tty(w.pid)), (cat.pid, parent_and_tty(cat.pid))];

    // 1. Wedge gen 1 shortly after its first `alive` (well before the 4 s watchdog period, so
    // served_clean == false): watchdog kills it (watchdog_kills -> 1).
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, WEDGE_INPUT).unwrap();
    wait_until(15, "watchdog killed served gen 1", || !alive(brain1));
    drop(c);
    // Connect once so we know gen 2 sent `alive` (served == true), then immediately send SIGUSR1
    // well before 4 s of clean serving: watchdog_kills == 1 enables rescue even after `alive`.
    let c2 = d.reconnect(&instance);
    assert_eq!(c2.welcome.generation, Some(2));
    drop(c2);
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };

    let mut c = d.reconnect(&instance);
    wait_until(15, "rescued holder's brain gen 3", || {
        c = d.reconnect(&instance);
        c.welcome.generation == Some(3)
    });
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 1);
    for (pid, pt) in &before {
        assert!(alive(*pid) && &parent_and_tty(*pid) == pt);
    }
    assert!(!hup.exists());
    assert!(d.log().contains("unrecovered watchdog kill(s); killing it before rescue re-exec"), "{}", d.log());

    // 2. Wedge gen 3 shortly after start (watchdog_kills -> 1), then let gen 4 serve cleanly until
    // the holder logs that watchdog_kills cleared (no sleep-based guessing), and confirm SIGUSR1
    // is refused again.
    let brain3 = c.welcome.pid.unwrap();
    let s3 = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s3.handle, WEDGE_INPUT).unwrap();
    wait_until(15, "watchdog killed gen 3", || !alive(brain3));
    drop(c);
    let mut c4 = d.reconnect(&instance);
    assert_eq!(c4.welcome.generation, Some(4));
    wait_until(15, "watchdog_kills cleared after clean serve", || d.log().contains("served cleanly past the watchdog"));
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "serving refusal logged after clean watchdog period", || {
        d.log().contains("is serving; use g3d upgrade --holder")
    });
    assert_eq!(status(&mut c4).daemon.holder.upgrades, 1, "must not re-exec after serving cleanly past watchdog");
}

/// A brain that served cleanly for a full watchdog period (`served_clean == true`), then suffers a
/// one-off watchdog kill, must NOT increment `watchdog_kills`: if the next brain is healthy and
/// takes time to restore, `SIGUSR1` is refused rather than killing it mid-restore.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_refuses_slow_restore_after_cleanly_served_brains_watchdog_kill() {
    const WEDGE_INPUT: &[u8] = b"\x00g3d-termd-test-wedge\x00";
    let d = Daemon::start_env(
        &["--idle-exit", "0", "--brain-watchdog", "2", "--brain-restart-delay-ms", "50"],
        &[("G3D_TERMD_TEST_BRAIN_HANG_FILE", "hang")],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain1 = c.welcome.pid.unwrap();
    let cat = create(&mut c, "cat", &["cat"], 40, 5);
    let s = subscribe(&mut c, "cat", Role::Attach, None);

    // Let gen 1 serve cleanly past one full 2 s watchdog period (heartbeat is 333 ms, so 3 s gives
    // plenty of margin for served_clean == true).
    std::thread::sleep(Duration::from_secs(3));

    // Arm a 1500 ms slow restore for gen 2, then wedge gen 1 so the watchdog kills it.
    std::fs::write(d.dir.join("hang"), "1500").unwrap();
    c.input(s.handle, WEDGE_INPUT).unwrap();
    wait_until(15, "watchdog killed cleanly-served gen 1", || !alive(brain1));
    drop(c);

    wait_until(10, "slow-restoring gen 2 started", || d.log().contains("pauses 1500 ms before serving"));
    std::fs::remove_file(d.dir.join("hang")).unwrap();

    // SIGUSR1 during gen 2's healthy slow restore must be refused (watchdog_kills stayed 0).
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "starting refusal logged", || d.log().contains("is starting; if it is wedged, the watchdog ends it"));

    let mut c2 = d.reconnect(&instance);
    assert_eq!(c2.welcome.generation, Some(2), "gen 2 finished starting instead of being killed");
    assert_eq!(status(&mut c2).daemon.holder.upgrades, 0, "holder must not have re-exec'd");
    let s2 = subscribe(&mut c2, "cat", Role::Attach, None);
    c2.input(s2.handle, b"clean-wd-kept\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c2, &mut seen, 10, |s| contains(&s.output, b"clean-wd-kept\r\nclean-wd-kept"));
    assert!(alive(cat.pid));
}

/// A healthy serving brain (`alive` received) strictly refuses `SIGUSR1`: nothing re-execs and
/// every connection stays open.
#[test]
fn rescue_refuses_a_serving_brain() {
    let d = Daemon::start();
    let mut c = d.client();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let a = create(&mut c, "a", &["cat"], 40, 5);
    let s = subscribe(&mut c, "a", Role::Attach, None);
    // The brain sends `alive` as soon as it enters server::run; wait until the holder has seen it.
    std::thread::sleep(Duration::from_millis(100));
    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(5, "refusal logged", || d.log().contains("is serving; use g3d upgrade --holder"));
    assert_eq!(status(&mut c).daemon.holder.upgrades, 0);
    assert_eq!(d.brain_pid(), brain, "same brain stayed serving");
    c.input(s.handle, b"still-serving\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"still-serving\r\nstill-serving"));
    assert!(alive(a.pid));
}

/// If the binary on disk fails the trial `--check-holder-record`, rescue aborts without exec'ing
/// and keeps every shell alive; once a working binary is put back, rescue succeeds.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_with_a_bad_binary_on_disk_keeps_every_shell_alive() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rescue-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let exe = dir.join("g3d-termd-live");
    std::fs::copy(bin(), &exe).unwrap();
    let fail = dir.join("fail");
    let d = start_from_exe(
        &exe,
        dir.clone(),
        &[
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", &fail)],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let before = parent_and_tty(w.pid);
    drop(c);

    // Enter brain_failed.
    std::fs::write(&fail, "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );

    // Atomically replace the binary on disk with a broken script: rescue must refuse and keep
    // the holder and shell alive.
    let bad = dir.join("g3d-termd-bad");
    std::fs::write(&bad, "#!/bin/sh\necho 'broken binary' >&2\nexit 3\n").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&bad, &exe).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(10, "rescue failed logged", || d.log().contains("rescue FAILED:"));
    assert!(alive(holder) && alive(w.pid) && !hup.exists(), "holder and shell survived a bad binary");

    // Put a working binary back on disk, clear fail_file, and rescue again: recovers every shell.
    let good = dir.join("g3d-termd-good");
    std::fs::copy(bin(), &good).unwrap();
    std::fs::rename(&good, &exe).unwrap();
    std::fs::remove_file(&fail).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.holder.as_ref().map(|h| h.pid), Some(holder));
    assert_eq!(status(&mut c).daemon.holder.upgrades, 1);
    assert!(alive(w.pid) && parent_and_tty(w.pid) == before && !hup.exists());
}

/// If `execv` fails on the rescue path AFTER `--check-holder-record` passed (e.g. the binary on
/// disk vanished in between), the holder keeps every shell alive, rolls back its fds and upgrade
/// count, logs the failure, and records `upgrade_failed` once a brain starts again.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_execv_failure_after_passed_check_keeps_every_shell_alive() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir =
        std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rescue-execfail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let exe = dir.join("g3d-termd-live");
    std::fs::copy(bin(), &exe).unwrap();
    let fail = dir.join("fail");
    let d = start_from_exe(
        &exe,
        dir.clone(),
        &[
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        &[("G3D_TERMD_TEST_BRAIN_FAIL_FILE", &fail)],
    );
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let hup = d.dir.join("hup");
    let w = hup_watcher(&mut c, "watcher", &hup);
    let cat = create(&mut c, "cat", &["cat"], 40, 5);
    let before = [(w.pid, parent_and_tty(w.pid)), (cat.pid, parent_and_tty(cat.pid))];
    drop(c);

    // Enter brain_failed.
    std::fs::write(&fail, "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );

    // Replace exe with a wrapper that unlinks itself during --check-holder-record and then runs
    // the real binary: the trial check passes, then execv(self.exe) fails with ENOENT.
    let vanish = dir.join("g3d-termd-vanish");
    std::fs::write(
        &vanish,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' --check-holder-record '*) rm -f \"$0\";; esac\nexec '{}' \"$@\"\n",
            bin()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&vanish, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&vanish, &exe).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    wait_until(10, "rescue execv failure logged", || {
        d.log().contains("rescue FAILED: the holder could not re-exec into")
    });
    assert!(alive(holder) && !hup.exists(), "holder survived failed execv without hanging up shells");
    for (pid, pt) in &before {
        assert!(alive(*pid) && &parent_and_tty(*pid) == pt);
    }

    // Restore the binary on disk, clear fail, and retry with SIGHUP: the old holder carries on,
    // its brain reports upgrade_failed, upgrades stayed 0, and every shell still works.
    let good = dir.join("g3d-termd-good");
    std::fs::copy(bin(), &good).unwrap();
    std::fs::rename(&good, &exe).unwrap();
    std::fs::remove_file(&fail).unwrap();
    unsafe { libc::kill(holder as i32, libc::SIGHUP) };

    let mut c = d.reconnect(&instance);
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 0, "failed execv must not increment upgrades");
    assert!(
        st.errors.iter().any(|e| e.code == "upgrade_failed"),
        "failed rescue execv should record upgrade_failed: {:?}",
        st.errors
    );
    let s = subscribe(&mut c, "cat", Role::Attach, None);
    c.input(s.handle, b"survived-execfail\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"survived-execfail\r\nsurvived-execfail"));
    assert!(!hup.exists());
}

/// A holder started with `SIGUSR1` blocked in its inherited signal mask must unblock it in `run()`
/// so rescue still works.
#[cfg(feature = "test-hooks")]
#[test]
fn rescue_works_when_holder_starts_with_sigusr1_blocked() {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::process::CommandExt;
    let dir =
        std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rescue-blocked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let socket = dir.join("termd-test.sock");
    let fail = dir.join("fail");
    let mut cmd = std::process::Command::new(bin());
    cmd.arg("--socket")
        .arg(&socket)
        .args([
            "--env-source",
            "daemon",
            "--config",
            &dir.join("termd.toml").display().to_string(),
            "--idle-exit",
            "0",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ])
        .env("G3D_TERMD_TEST_HOOKS", "1")
        .env("G3D_TERMD_TEST_BRAIN_FAIL_FILE", &fail)
        .stdin(std::process::Stdio::null())
        .stderr(std::fs::File::create(dir.join("daemon.log")).unwrap());
    // SAFETY: pre_exec calls only async-signal-safe sigemptyset/sigaddset/sigprocmask.
    unsafe {
        cmd.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    let d = Daemon { dir, socket, child: Some(child), detached: None };
    wait_until(5, "daemon socket", || std::os::unix::net::UnixStream::connect(&d.socket).is_ok());

    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let holder = d.pid();
    let brain = c.welcome.pid.unwrap();
    let a = create(&mut c, "a", &["cat"], 40, 5);
    drop(c);

    std::fs::write(&fail, "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    wait_until(
        10,
        "brain_failed",
        || matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)),
    );
    std::fs::remove_file(&fail).unwrap();

    unsafe { libc::kill(holder as i32, libc::SIGUSR1) };
    let mut c = d.reconnect(&instance);
    let st = status(&mut c);
    assert_eq!(st.daemon.holder.pid, holder);
    assert_eq!(st.daemon.holder.upgrades, 1);
    assert!(alive(a.pid));
}
