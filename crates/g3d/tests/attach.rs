//! `g3d attach` driven through a real PTY, expect-style: the repaint arrives, typing
//! reaches the shell, terminal queries never reach the outer terminal, the detach chord
//! leaves the terminal running, and `--take` makes this window's size the terminal's.
//! Runs its own daemon (the `g3d-termd` built beside `g3d`: `cargo test --workspace`).

use g3d::Client;
use g3d_wire::*;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Daemon {
    dir: PathBuf,
    socket: PathBuf,
    child: Child,
}

impl Daemon {
    fn start() -> Self {
        Self::start_env(&[])
    }

    /// A daemon whose own environment (the start values, with `--env-source daemon`) adds `env`.
    fn start_env(env: &[(&str, &str)]) -> Self {
        Self::spawn(&["--env-source", "daemon"], |cmd, _| {
            cmd.envs(env.iter().copied());
        })
    }

    /// A daemon whose session source (the user manager) is the test hook's file holding `vars`.
    fn start_session(vars: &[&str]) -> Self {
        let data: Vec<String> = vars.iter().map(|v| format!("{v:?}")).collect();
        Self::spawn(&["--env-source", "auto"], |cmd, dir| {
            let f = dir.join("manager.json");
            std::fs::write(&f, format!(r#"{{"type":"as","data":[{}]}}"#, data.join(","))).unwrap();
            cmd.env("G3D_TERMD_TEST_HOOKS", "1").env("G3D_TERMD_TEST_SESSION_ENV_FILE", f);
        })
    }

    fn spawn(args: &[&str], setup: impl FnOnce(&mut Command, &std::path::Path)) -> Self {
        let g3d = PathBuf::from(env!("CARGO_BIN_EXE_g3d"));
        let termd = g3d.with_file_name("g3d-termd");
        assert!(termd.is_file(), "no {} — run `cargo test --workspace` so the daemon is built", termd.display());
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("attach-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
        }
        let socket = dir.join("termd-attach.sock");
        let mut cmd = Command::new(termd);
        // Never the person's own termd.toml.
        cmd.arg("--socket").arg(&socket).args(["--idle-exit", "0", "--config"]).arg(dir.join("termd.toml")).args(args);
        setup(&mut cmd, &dir);
        let child = cmd.stderr(std::fs::File::create(dir.join("daemon.log")).unwrap()).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < until, "daemon did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon { dir, socket, child }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let until = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().unwrap().is_none() {
            if Instant::now() > until {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `g3d` running on a PTY we hold the master of: the stand-in for Ghostty.
struct Outer {
    master: OwnedFd,
    child: Child,
    seen: Vec<u8>,
}

impl Outer {
    fn spawn(socket: &std::path::Path, args: &[&str], cols: u16, rows: u16) -> Self {
        Self::spawn_with(socket, args, cols, rows, |_, _| {})
    }

    /// `setup` shapes g3d's command (its environment), given the PTY's name.
    fn spawn_with(
        socket: &std::path::Path,
        args: &[&str],
        cols: u16,
        rows: u16,
        setup: impl FnOnce(&mut Command, &str),
    ) -> Self {
        // macOS's posix_openpt takes no O_CLOEXEC; a test can set it after.
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = rustix::fs::open(
            name.as_c_str(),
            rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        // After the slave is open: macOS refuses TIOCSWINSZ on a master with no slave (ENOTTY).
        rustix::termios::tcsetwinsize(
            &master,
            rustix::termios::Winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 },
        )
        .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        cmd.arg("--socket").arg(socket).args(args);
        setup(&mut cmd, &name.to_string_lossy());
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        rustix::fs::fcntl_setfl(master.as_fd(), rustix::fs::OFlags::NONBLOCK).unwrap();
        Outer { master, child, seen: Vec::new() }
    }

    fn pump(&mut self) {
        let mut buf = [0u8; 65536];
        loop {
            match rustix::io::read(&self.master, &mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => self.seen.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn expect(&mut self, needle: &[u8], secs: u64) {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            self.pump();
            if self.seen.windows(needle.len()).any(|w| w == needle) {
                return;
            }
            assert!(
                Instant::now() < until,
                "never saw {:?}; outer terminal got {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&self.seen)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn type_(&self, b: &[u8]) {
        rustix::io::write(&self.master, b).unwrap();
    }

    fn wait_exit(&mut self, secs: u64) -> std::process::ExitStatus {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            self.pump();
            if let Some(s) = self.child.try_wait().unwrap() {
                self.pump();
                return s;
            }
            assert!(
                Instant::now() < until,
                "g3d did not exit; outer terminal got {:?}",
                String::from_utf8_lossy(&self.seen)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Event-driven wait for `needle` on the PTY master using `poll(2)` (no sleeps).
    #[track_caller]
    fn expect_poll(&mut self, needle: &[u8], secs: u64) {
        use std::os::fd::AsRawFd;
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut buf = [0u8; 65536];
        loop {
            if self.seen.windows(needle.len()).any(|w| w == needle) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "never saw {:?}; outer terminal got {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&self.seen)
            );
            let mut pfd = libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: valid single pollfd owned here.
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll master: {e}");
            }
            assert!(
                rc > 0,
                "never saw {:?}; outer terminal got {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&self.seen)
            );
            match rustix::io::read(&self.master, &mut buf) {
                Ok(0) | Err(rustix::io::Errno::IO) => {
                    assert!(
                        self.seen.windows(needle.len()).any(|w| w == needle),
                        "PTY reached EOF before {:?}; outer terminal got {:?}",
                        String::from_utf8_lossy(needle),
                        String::from_utf8_lossy(&self.seen)
                    );
                    return;
                }
                Ok(n) => self.seen.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::AGAIN) => {
                    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        assert!(
                            self.seen.windows(needle.len()).any(|w| w == needle),
                            "PTY hung up before {:?}; outer terminal got {:?}",
                            String::from_utf8_lossy(needle),
                            String::from_utf8_lossy(&self.seen)
                        );
                        return;
                    }
                }
                Err(e) => panic!("read master: {e}"),
            }
        }
    }

    /// Event-driven wait for the PTY to reach EOF (all slave fds closed when `g3d` exits) and then
    /// reap the process via blocking `wait()` (no sleeps).
    #[track_caller]
    fn wait_exit_event(&mut self, secs: u64) -> std::process::ExitStatus {
        use std::os::fd::AsRawFd;
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut buf = [0u8; 65536];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "g3d did not exit within {secs} s; outer terminal got {:?}",
                String::from_utf8_lossy(&self.seen)
            );
            let mut pfd = libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: valid single pollfd owned here.
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll master: {e}");
            }
            assert!(
                rc > 0,
                "g3d did not exit within {secs} s; outer terminal got {:?}",
                String::from_utf8_lossy(&self.seen)
            );
            match rustix::io::read(&self.master, &mut buf) {
                Ok(0) | Err(rustix::io::Errno::IO) => break,
                Ok(n) => self.seen.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::AGAIN) => {
                    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                        break;
                    }
                }
                Err(e) => panic!("read master: {e}"),
            }
        }
        self.child.wait().unwrap()
    }
}

impl Drop for Outer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn list(socket: &std::path::Path) -> Vec<TermInfo> {
    let mut c = Client::connect(socket, "test").unwrap();
    c.request::<ListReply>(Op::List).unwrap().terminals
}

#[test]
fn attach_repaints_types_filters_queries_and_detaches() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let mut env = std::collections::BTreeMap::new();
    env.insert("PS1".to_string(), Some("$ ".to_string()));
    env.insert("ENV".to_string(), None);
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into()]),
            cols: 80,
            rows: 24,
            env: Some(env),
            ..Default::default()
        }))
        .unwrap();
    let s: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Attach,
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
    c.input(s.handle, b"echo BEFORE-$((40+2))\r").unwrap();
    std::thread::sleep(Duration::from_millis(500));

    let mut o = Outer::spawn(&d.socket, &["attach", "t"], 80, 24);
    o.expect(b"BEFORE-42", 10); // the repaint carried the screen
    o.type_(b"echo typed-$((1+2))\r");
    o.expect(b"typed-3", 10);
    // The shell asks the terminal for the cursor position and device attributes. termd
    // answered; the outer terminal must never see the questions (or it would answer too).
    // (dd swallows the answers termd sends back, so they don't land on the next prompt.)
    o.type_(b"stty -echo -icanon min 0 time 5; printf '\\033[6n\\033[c\\033]11;?\\033\\\\'; dd bs=512 count=1 >/dev/null 2>&1; stty sane; echo Q-DONE\r");
    o.expect(b"Q-DONE\r\n", 10);
    let s = String::from_utf8_lossy(&o.seen).into_owned();
    assert!(
        !s.contains("\x1b[6n") && !s.contains("\x1b[c") && !s.contains("\x1b]11;?"),
        "a query reached the outer terminal"
    );
    // Detach: Ctrl-\ twice. The terminal keeps running.
    o.type_(b"\x1c\x1c");
    let st = o.wait_exit(5);
    assert!(st.success());
    o.expect(b"[detached from t]", 2);
    let l = list(&d.socket);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].subscribers.attach, 1, "only the test's own subscription is left");

    // watch: read-only, quits on Ctrl-C.
    let mut w = Outer::spawn(&d.socket, &["watch", "t"], 80, 24);
    w.expect(b"typed-3", 10);
    w.type_(b"echo SHOULD-NOT-RUN\r\x03");
    assert!(w.wait_exit(5).success());
    std::thread::sleep(Duration::from_millis(300));
    let mut cap: CaptureReply =
        c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None })).unwrap();
    assert!(!cap.text.contains("SHOULD-NOT-RUN"), "watch typed into the terminal");

    // --take: this window's size becomes the terminal's, and follows it.
    let mut t = Outer::spawn(&d.socket, &["attach", "t", "--take"], 100, 30);
    t.expect(b"typed-3", 10);
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows, l[0].subscribers.own), (100, 30, 1));
    rustix::termios::tcsetwinsize(
        &t.master,
        rustix::termios::Winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 },
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        t.pump();
        let l = list(&d.socket);
        if (l[0].cols, l[0].rows) == (120, 40) {
            break;
        }
        assert!(Instant::now() < until, "the terminal did not follow the window: {}x{}", l[0].cols, l[0].rows);
        std::thread::sleep(Duration::from_millis(50));
    }
    t.type_(b"exit\r");
    let st = t.wait_exit(5);
    assert!(st.success());
    t.expect(b"[t exited]", 2);
    cap.text.clear();
    assert!(list(&d.socket).is_empty());
}

/// The brain's pid, from a fresh connection's WELCOME.
fn brain_pid(socket: &std::path::Path) -> i32 {
    Client::connect(socket, "test").unwrap().welcome.pid.unwrap() as i32
}

/// Waits until a brain other than `old` answers.
fn wait_new_brain(socket: &std::path::Path, old: i32) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(c) = Client::connect(socket, "test")
            && c.welcome.pid.is_some_and(|p| p as i32 != old)
        {
            return;
        }
        assert!(Instant::now() < until, "no new brain answered");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// attach and watch follow the restart rule (PROTOCOL.md "Restarts"), as the relay does: a brain
/// upgrade and a brain crash are ridden, the screen comes back and typing still reaches the shell.
#[test]
fn attach_and_watch_ride_an_upgrade_and_a_crash() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let env =
        std::collections::BTreeMap::from([("PS1".to_string(), Some("$ ".to_string())), ("ENV".to_string(), None)]);
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "r".into(),
            argv: Some(vec!["sh".into()]),
            cols: 80,
            rows: 24,
            env: Some(env),
            ..Default::default()
        }))
        .unwrap();
    drop(c);
    let mut a = Outer::spawn(&d.socket, &["attach", "r"], 80, 24);
    let mut w = Outer::spawn(&d.socket, &["watch", "r"], 80, 24);
    // Keys typed before the attach is up, or while it reconnects, may be dropped: type until
    // one lands.
    let typed = |o: &mut Outer, tag: &str| {
        let until = Instant::now() + Duration::from_secs(15);
        let want = format!("{tag}-{}", 6 * 7);
        loop {
            o.type_(format!("echo {tag}-$((6*7))\r").as_bytes());
            std::thread::sleep(Duration::from_millis(300));
            o.pump();
            if String::from_utf8_lossy(&o.seen).contains(&want) {
                return;
            }
            assert!(o.child.try_wait().unwrap().is_none(), "g3d exited: {:?}", String::from_utf8_lossy(&o.seen));
            assert!(Instant::now() < until, "typing never landed: {:?}", String::from_utf8_lossy(&o.seen));
        }
    };
    typed(&mut a, "first");
    w.expect(b"first-42", 10);

    // An upgrade: the brain hands over and every client gets ERROR restart.
    let old = brain_pid(&d.socket);
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();
    wait_new_brain(&d.socket, old);
    typed(&mut a, "upgraded");
    w.expect(b"upgraded-42", 10);
    assert!(w.child.try_wait().unwrap().is_none(), "watch left on the upgrade");

    // The holder replaces itself in place (g3d upgrade --holder): the same holder pid, the same
    // shell, and both clients ride it as they ride a brain upgrade.
    let holder = d.child.id();
    let old = brain_pid(&d.socket);
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let _: UpgradeReply = c.request(Op::Upgrade(Upgrade { binary: None, holder: Some(true) })).unwrap();
    wait_new_brain(&d.socket, old);
    typed(&mut a, "reexeced");
    w.expect(b"reexeced-42", 10);
    assert!(w.child.try_wait().unwrap().is_none(), "watch left on the holder's upgrade");
    let h: StatusReply = Client::connect(&d.socket, "test").unwrap().request(Op::Status).unwrap();
    assert_eq!((h.status.daemon.holder.pid, h.status.daemon.holder.upgrades), (holder, 1));

    // A crash: the connection drops with no word, and the holder starts a new brain.
    let old = brain_pid(&d.socket);
    unsafe { libc::kill(old, libc::SIGKILL) };
    wait_new_brain(&d.socket, old);
    typed(&mut a, "crashed");
    w.expect(b"crashed-42", 10);
    assert!(w.child.try_wait().unwrap().is_none(), "watch left on the crash");
    let seen = String::from_utf8_lossy(&a.seen).into_owned();
    assert!(!seen.contains("lost the daemon"), "{seen}");

    // The terminal ending still ends them both.
    a.type_(b"exit\r");
    assert!(a.wait_exit(10).success());
    a.expect(b"[r exited]", 2);
    assert!(w.wait_exit(10).success());
}

#[path = "../../g3d-termd/tests/common/procinfo.rs"]
mod procinfo;
use procinfo::environ;

/// How `g3d env` tags a name from the platform's session source (the daemon's test hook stands
/// in for it under that name).
#[cfg(target_os = "macos")]
const SESSION_TAG: &str = "session (launchd)";
#[cfg(not(target_os = "macos"))]
const SESSION_TAG: &str = "session (systemd-user)";

/// A second test-name filter (it matches no test) that only [`idle_argv`] passes.
const IDLE_MODE: &str = "g3d-idle-mode";

/// A program whose environment a test can read, for `g3d new <id> -- <it>`: this test binary,
/// idling in [`idle`]. Not `sleep`: macOS withholds an Apple platform binary's environment from
/// other processes.
fn idle_argv() -> [&'static str; 4] {
    static EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let exe = EXE.get_or_init(|| std::env::current_exe().unwrap().display().to_string());
    [exe, "--exact", "idle", IDLE_MODE]
}

/// As [`idle_argv`]'s program, waits; in an ordinary test run, does nothing.
#[test]
fn idle() {
    if std::env::args().any(|a| a == IDLE_MODE) {
        std::thread::sleep(Duration::from_secs(600));
    }
}

/// `g3d new` from a shell with an odd environment (a stale DISPLAY, a Rex tab's marker, a custom
/// FOO): its environment is the terminal's base, so FOO and even the stale DISPLAY arrive and the
/// marker doesn't; `--clean` sends none and the terminal gets the session's fresh DISPLAY; `-e`
/// sets or passes a name; `g3d env` tags every variable with its source. The session is the
/// daemon's test hook (a file standing in for the user manager): run with
/// `--features g3d-termd/test-hooks`, as docs/CHECKS.md says.
#[test]
fn new_sends_its_environment_and_clean_takes_the_sessions() {
    let d = Daemon::start_session(&["DISPLAY=:0", "XAUTHORITY=/run/user/0/xauth_session"]);
    let odd = |cmd: &mut Command| {
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", ":99")
            .env("REX_SESSION", "rex-tab-3")
            .env("FOO", "custom")
            .env("HERE", "passed")
            .env("TERM_PROGRAM", "Apple_Terminal");
    };
    let g3d = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        cmd.arg("--socket").arg(&d.socket).args(args);
        odd(&mut cmd);
        let out = cmd.stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "g3d {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let pid_of = |id: &str| list(&d.socket).into_iter().find(|t| t.id == id).map(|t| t.pid).unwrap();

    g3d(&[&["new", "sub", "-e", "BAR=asked", "-e", "HERE", "--"][..], &idle_argv()].concat());
    let e = environ(pid_of("sub"));
    let get = |k: &str| e.get(k).map(String::as_str);
    assert_eq!(get("FOO"), Some("custom"));
    assert_eq!(get("DISPLAY"), Some(":99"), "the caller's DISPLAY is its subshell's");
    assert_eq!(get("XAUTHORITY"), None, "the session's mixed into a caller's base");
    assert_eq!(get("REX_SESSION"), None, "the caller's tab marker reached the terminal");
    assert_eq!((get("BAR"), get("HERE")), (Some("asked"), Some("passed")));
    assert_eq!(get("TERM_PROGRAM"), Some("g3d-termd"));
    let shown = g3d(&["env", "sub"]);
    for line in ["caller ", "FOO=custom", "request ", "BAR=asked", "termd ", "TERM_PROGRAM=g3d-termd", "fill (passwd) "]
    {
        assert!(shown.contains(line), "g3d env lacks {line:?}:\n{shown}");
    }
    let tag = |out: &str, name: &str| {
        out.lines().find(|l| l.contains(&format!(" {name}="))).map(|l| l.split("  ").next().unwrap().trim().to_owned())
    };
    assert_eq!(tag(&shown, "DISPLAY").as_deref(), Some("caller"));
    let json: serde_json::Value = serde_json::from_str(&g3d(&["env", "sub", "--json"])).unwrap();
    assert!(json["env"].as_array().unwrap().iter().any(|v| v["name"] == "FOO" && v["source"] == "caller"), "{json}");

    // --clean: the session's DISPLAY, fresh; none of the caller's.
    g3d(&[&["new", "clean", "--clean", "-e", "HERE", "--"][..], &idle_argv()].concat());
    let e = environ(pid_of("clean"));
    assert_eq!(e.get("DISPLAY").map(String::as_str), Some(":0"), "the stale DISPLAY won over the session's");
    assert_eq!(
        e.get("XAUTHORITY").map(String::as_str),
        Some("/run/user/0/xauth_session"),
        "not the test hook's session: run `cargo test --workspace --features g3d-termd/test-hooks`"
    );
    assert_eq!((e.get("FOO"), e.get("REX_SESSION")), (None, None));
    assert_eq!(e.get("HERE").map(String::as_str), Some("passed"));
    let shown = g3d(&["env", "clean"]);
    assert_eq!(tag(&shown, "DISPLAY").as_deref(), Some(SESSION_TAG), "{shown}");
    assert!(!shown.lines().any(|l| l.starts_with("caller")), "{shown}");

    // `-e NAME` with a value the protocol can't carry is said, never sent as "unset".
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    cmd.arg("--socket").arg(&d.socket).args(["new", "latin", "--clean", "-e", "LATIN1", "--", "sleep", "600"]);
    odd(&mut cmd);
    use std::os::unix::ffi::OsStrExt;
    cmd.env("LATIN1", std::ffi::OsStr::from_bytes(b"caf\xe9"));
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("LATIN1") && err.contains("UTF-8"), "{err}");
    assert!(!list(&d.socket).iter().any(|t| t.id == "latin"));

    // A caller whose PATH holds `.` starts a program from its own directory, as its shell does.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    cmd.arg("--socket").arg(&d.socket).args(["new", "dot", "--", "sh", "-c", "sleep 600"]);
    odd(&mut cmd);
    cmd.env("PATH", ".:/nonexistent").current_dir("/bin");
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Found in the caller's own directory (`/bin`, as the OS spells it): `<dir>/sh`.
    let said = String::from_utf8_lossy(&out.stdout);
    let dir = std::fs::canonicalize("/bin").unwrap();
    assert!(said.contains(&format!(": {}/sh -c sleep 600 in {}", dir.display(), dir.display())), "{said}");
}

/// The socket a namespace lives at doesn't depend on the starter's environment: a relay or daemon
/// started from `env -i` (or cron, or a service manager) and a desktop shell find the same one.
#[test]
fn the_socket_path_does_not_depend_on_the_environment() {
    let ns = format!("probe-{}", std::process::id());
    let ls = |setup: &dyn Fn(&mut Command)| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        cmd.args(["--ns", &ns, "ls"]);
        setup(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "a daemon answered for {ns}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stripped = ls(&|c| {
        c.env_clear();
    });
    let desktop = ls(&|c| {
        c.env_remove("G3D_TERMD_DIR").env("XDG_RUNTIME_DIR", "/nonexistent/runtime").env("TMPDIR", "/nonexistent/tmp");
    });
    assert!(stripped.contains("no daemon at /"), "{stripped}");
    assert_eq!(stripped, desktop);
}

/// `g3d upgrade --holder` while the namespace ends under it (SIGTERM to the holder in the commit's
/// drain): it says the namespace ended and fails, at once, rather than waiting out its window or
/// claiming every terminal carried over. Uses the daemon's commit-hold test hook: run with
/// `--features g3d-termd/test-hooks`, as docs/CHECKS.md says.
#[test]
fn upgrade_says_so_when_the_namespace_ends_during_it() {
    use std::io::{Read, Write};
    let mut d = Daemon::spawn(&["--env-source", "daemon"], |cmd, dir| {
        cmd.env("G3D_TERMD_TEST_HOOKS", "1")
            .env("G3D_TERMD_TEST_COMMIT_ENTERED_FILE", dir.join("commit-entered.fifo"))
            .env("G3D_TERMD_TEST_COMMIT_HOLD_FILE", dir.join("commit-hold.fifo"));
    });
    let entered_path = d.dir.join("commit-entered.fifo");
    let hold_path = d.dir.join("commit-hold.fifo");
    for p in [&entered_path, &hold_path] {
        assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
    }
    let mut entered = std::fs::OpenOptions::new().read(true).write(true).open(&entered_path).unwrap();
    let hold = std::fs::OpenOptions::new().read(true).write(true).open(&hold_path).unwrap();
    struct ReleaseHold(std::fs::File);
    impl Drop for ReleaseHold {
        fn drop(&mut self) {
            let _ = self.0.write_all(b"g");
        }
    }
    let _hold_guard = ReleaseHold(hold);

    let mut c = Client::connect(&d.socket, "test").unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "a".into(),
            argv: Some(vec!["sleep".into(), "1793".into()]),
            cols: 40,
            rows: 5,
            ..Default::default()
        }))
        .unwrap();
    let out = d.dir.join("upgrade.out");
    let mut up = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder"])
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(d.dir.join("upgrade.err")).unwrap())
        .spawn()
        .unwrap();
    // Wait event-driven on the FIFO seam so SIGTERM lands deterministically during commit.
    let mut pfds = [rustix::event::PollFd::new(&entered, rustix::event::PollFlags::IN)];
    let ts = rustix::event::Timespec { tv_sec: 15, tv_nsec: 0 };
    assert_eq!(
        rustix::event::poll(&mut pfds, Some(&ts)).unwrap(),
        1,
        "no commit (run with `--features g3d-termd/test-hooks`)"
    );
    let mut mark = [0u8; 7];
    entered.read_exact(&mut mark).unwrap();
    assert_eq!(&mark, b"commit\n");
    unsafe { libc::kill(d.child.id() as i32, libc::SIGTERM) };
    let st = up.wait().unwrap();
    let err = std::fs::read_to_string(d.dir.join("upgrade.err")).unwrap();
    assert!(!st.success(), "it claimed success: {}", std::fs::read_to_string(&out).unwrap());
    assert!(err.contains("the namespace ended meanwhile"), "{err}");
    let _ = d.child.wait();
}

/// `g3d upgrade --holder --rescue`: refused while a brain serves, named by plain `g3d upgrade
/// --holder` when no brain serves, and re-execs a failed holder in place keeping every terminal.
#[test]
fn upgrade_holder_rescue_cli_refuses_serving_names_rescue_and_recovers_failed_holder() {
    let d = Daemon::spawn(
        &[
            "--env-source",
            "daemon",
            "--brain-start-burst",
            "2",
            "--brain-restart-delay-ms",
            "50",
            "--brain-failed-backoff",
            "600",
        ],
        |cmd, dir| {
            cmd.env("G3D_TERMD_TEST_HOOKS", "1").env("G3D_TERMD_TEST_BRAIN_FAIL_FILE", dir.join("fail"));
        },
    );
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let holder = d.child.id();
    let brain = c.welcome.pid.unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "a".into(),
            argv: Some(vec!["cat".into()]),
            cols: 40,
            rows: 5,
            ..Default::default()
        }))
        .unwrap();
    drop(c);

    // 1. Serving brain: --rescue refuses and points at plain `g3d upgrade --holder`.
    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder", "--rescue"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "should refuse while brain serves");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("is serving") && err.contains("g3d upgrade --holder"), "{err}");

    // 2. Enter brain_failed.
    std::fs::write(d.dir.join("fail"), "").unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let until = Instant::now() + Duration::from_secs(10);
    while !matches!(Client::connect(&d.socket, "test"), Err(e) if e.code() == Some(code::BRAIN_FAILED)) {
        assert!(Instant::now() < until, "never reached brain_failed");
        std::thread::sleep(Duration::from_millis(20));
    }

    // 3. Plain `g3d upgrade --holder` with no serving brain names `--rescue`.
    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "plain upgrade --holder must fail with no brain");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--rescue"), "{err}");

    // 4. `g3d upgrade --holder --rescue` re-execs the holder in place and restores the terminal.
    std::fs::remove_file(d.dir.join("fail")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder", "--rescue"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "rescue failed:\nstdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("rescued the holder"), "{stdout}");
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let st: StatusReply = c.request(Op::Status).unwrap();
    assert_eq!(st.status.daemon.holder.pid, holder);
    assert_eq!(st.status.daemon.holder.upgrades, 1);
    assert_eq!(st.status.daemon.brain.last_start.reason, "crash");
    assert_eq!(st.status.terminals.len(), 1);
    assert_eq!(st.status.terminals[0].id, "a");
}

fn mkdtemp(prefix: &str) -> std::path::PathBuf {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let tmpl = CString::new(format!("/tmp/{prefix}-XXXXXX")).unwrap();
    let mut buf = tmpl.into_bytes_with_nul();
    // SAFETY: mutable NUL-terminated mkdtemp template.
    let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
    assert!(!ptr.is_null(), "mkdtemp failed: {}", std::io::Error::last_os_error());
    buf.pop();
    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&buf))
}

fn plant_forged_holder(dir: &std::path::Path, pid: u32) -> (std::path::PathBuf, std::fs::File, std::fs::File) {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let sock = dir.join("termd-forged.sock");
    let lock_path = std::path::PathBuf::from(format!("{}.lock", sock.display()));
    let info_path = std::path::PathBuf::from(format!("{}.holder", sock.display()));
    let mut lf = std::fs::File::create(&lock_path).unwrap();
    assert_eq!(unsafe { libc::flock(lf.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    writeln!(lf, "{pid}").unwrap();
    let mut hf = std::fs::File::create(&info_path).unwrap();
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    #[cfg(target_os = "linux")]
    const SETLK: libc::c_int = libc::F_OFD_SETLK;
    #[cfg(not(target_os = "linux"))]
    const SETLK: libc::c_int = libc::F_SETLK;
    assert_eq!(unsafe { libc::fcntl(hf.as_raw_fd(), SETLK, &fl) }, 0);
    writeln!(hf, r#"{{"pid":{pid},"instance":"forged","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}}"#)
        .unwrap();
    (sock, lf, hf)
}

/// `g3d upgrade --holder --rescue` pointed at an unsafe (0755) socket directory must fail on the
/// directory check and never read `.lock`/`.holder` or signal the pid they name.
#[test]
fn upgrade_holder_rescue_refuses_unsafe_socket_dir_without_signaling_pid() {
    use std::os::unix::fs::PermissionsExt;

    let dir = mkdtemp("g3d-rescue-0755");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    // A bystander process whose pid is planted into forged locked .lock and .holder files.
    let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
    let (sock, lf, hf) = plant_forged_holder(&dir, bystander.id());

    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&sock)
        .args(["upgrade", "--holder", "--rescue"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must fail on unsafe 0755 dir");
    assert!(err.contains("unsafe mode"), "expected unsafe mode error, got: {err}");
    // Give any stray signal time to land if one had been sent.
    std::thread::sleep(Duration::from_millis(100));
    assert!(bystander.try_wait().unwrap().is_none(), "bystander process must not have been signaled");

    let _ = bystander.kill();
    let _ = bystander.wait();
    drop(hf);
    drop(lf);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `g3d upgrade --holder --rescue` pointed through a symlinked directory must fail on the
/// `O_NOFOLLOW` directory check and never signal the pid planted inside.
#[test]
fn upgrade_holder_rescue_refuses_symlink_socket_dir_without_signaling_pid() {
    let real = mkdtemp("g3d-rescue-real");
    let link_parent = mkdtemp("g3d-rescue-sym");
    let link = link_parent.join("sym");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
    let (_real_sock, lf, hf) = plant_forged_holder(&real, bystander.id());
    let sym_sock = link.join("termd-forged.sock");

    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&sym_sock)
        .args(["upgrade", "--holder", "--rescue"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must fail on symlinked socket dir");
    assert!(err.contains("not a real directory"), "expected symlink error, got: {err}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(bystander.try_wait().unwrap().is_none(), "bystander process must not have been signaled");

    let _ = bystander.kill();
    let _ = bystander.wait();
    drop(hf);
    drop(lf);
    let _ = std::fs::remove_dir_all(&real);
    let _ = std::fs::remove_dir_all(&link_parent);
}

/// `g3d upgrade --holder --rescue` against a wedged brain (after an unserved failure): times out
/// on the 10 s `WELCOME` probe, sends `SIGUSR1`, re-execs the holder in place, and restores every
/// terminal.
#[test]
fn upgrade_holder_rescue_cli_times_out_on_wedged_brain_and_rescues() {
    let d = Daemon::spawn(
        &["--env-source", "daemon", "--brain-watchdog", "30", "--brain-restart-delay-ms", "50"],
        |cmd, dir| {
            cmd.env("G3D_TERMD_TEST_HOOKS", "1")
                .env("G3D_TERMD_TEST_BRAIN_FAIL_FILE", dir.join("fail"))
                .env("G3D_TERMD_TEST_BRAIN_HANG_FILE", dir.join("hang"));
        },
    );
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let holder = d.child.id();
    let brain1 = c.welcome.pid.unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "a".into(),
            argv: Some(vec!["cat".into()]),
            cols: 40,
            rows: 5,
            ..Default::default()
        }))
        .unwrap();
    drop(c);

    // 1. Fail gen 2 unserved (unserved_failures -> 1) with `hang` already armed so gen 3 parks
    // as soon as we remove `fail`.
    let fail = d.dir.join("fail");
    let hang = d.dir.join("hang");
    std::fs::write(&fail, "").unwrap();
    std::fs::write(&hang, "").unwrap();
    unsafe { libc::kill(brain1 as i32, libc::SIGKILL) };
    let log_path = d.dir.join("daemon.log");
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("exit code 3") {
            let _ = std::fs::remove_file(&fail);
            break;
        }
        assert!(Instant::now() < until, "gen 2 never exited unserved:\n{log}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("this brain hangs before serving") {
            break;
        }
        assert!(Instant::now() < until, "gen 3 never parked:\n{log}");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Remove `hang` now: gen 3 stays parked (30 s watchdog) while the rescued holder's brain will
    // start cleanly right away with zero race.
    std::fs::remove_file(&hang).unwrap();

    // 2. `g3d upgrade --holder --rescue` times out on the 10 s WELCOME probe, sends SIGUSR1, and
    // rescues the holder in place.
    let out = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder", "--rescue"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "CLI rescue failed:\nstdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("no brain answered within 10 s") && stderr.contains("sent SIGUSR1"), "{stderr}");
    assert!(stdout.contains("rescued the holder"), "{stdout}");

    let mut c = Client::connect(&d.socket, "test").unwrap();
    let st: StatusReply = c.request(Op::Status).unwrap();
    assert_eq!(st.status.daemon.holder.pid, holder);
    assert_eq!(st.status.daemon.holder.upgrades, 1);
    assert_eq!(st.status.daemon.brain.last_start.reason, "crash");
    assert_eq!(st.status.terminals.len(), 1);
    assert_eq!(st.status.terminals[0].id, "a");
}

fn scrub_attach_env(cmd: &mut Command) {
    for k in ["CLAUDECODE", "AI_AGENT", "AGENT_NAME", "G3D_TERMD_SOCKET", "G3D_RECONNECT_WINDOW", "G3D_DETACH_KEY"] {
        cmd.env_remove(k);
    }
}

/// `g3d attach` exits cleanly (status 0) on `ERROR exiting` without entering `start::reconnect`,
/// and exits cleanly when a real scratch daemon stops (`Op::Stop`). No sleeps: waits on PTY
/// `poll(2)`, socket frames, and process exit.
#[test]
fn attach_exits_on_exiting_without_reconnecting() {
    use g3d_wire::frame::{self, ty};
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    // 1. Wire-level proof: a listener accepts the first connection, completes HELLO/WELCOME +
    //    subscribe + REPAINT, then sends `ERROR exiting` and closes the connection while keeping
    //    the listening socket bound. Any reconnect attempt increments `reconnects`.
    let dir = mkdtemp("g3d-exit");
    let sock = dir.join("termd-exit.sock");
    let ln = UnixListener::bind(&sock).unwrap();
    let (send_exit_tx, send_exit_rx) = mpsc::channel::<()>();
    let stopping = Arc::new(AtomicBool::new(false));
    let reconnects = Arc::new(AtomicUsize::new(0));
    let stopping_srv = stopping.clone();
    let reconnects_srv = reconnects.clone();

    let server = std::thread::spawn(move || {
        let (mut s, _) = ln.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut next_frame = |s: &mut UnixStream| -> Frame {
            loop {
                if let Some(f) = dec.next_frame().unwrap() {
                    return f;
                }
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "client closed before expected frame");
                dec.feed(&buf[..n]);
            }
        };

        let hello = next_frame(&mut s);
        assert_eq!(hello.ty, ty::HELLO);
        let welcome = Welcome {
            proto: PROTO,
            daemon: "g3d-termd/test".into(),
            engine: "mock".into(),
            ns: Some("exit-test".into()),
            pid: Some(std::process::id()),
            features: DAEMON_FEATURES.map(String::from).to_vec(),
            max_frame: frame::DEFAULT_MAX_FRAME as u64,
            instance: Some("inst-exiting-001".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome)).unwrap();

        let req_frame = next_frame(&mut s);
        assert_eq!(req_frame.ty, ty::REQUEST);
        let req: Request = serde_json::from_slice(&req_frame.payload).unwrap();
        let sub_reply = SubscribeReply {
            handle: 1,
            role: Role::Attach,
            seq: 5,
            cols: 80,
            rows: 24,
            transient: None,
            generation: None,
            lease: None,
            owner_seq: None,
            created_at: None,
        };
        s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_reply })).unwrap();
        let head = RepaintHead { seq: 5, cols: 80, rows: 24, flags: 0 };
        s.write_all(&frame::encode_repaint(1, head, b"READY")).unwrap();

        // Wait until `g3d attach` has displayed READY, then deliver `ERROR exiting`.
        if send_exit_rx.recv().is_err() {
            return;
        }
        let err = WireError::new(
            code::EXITING,
            "the namespace is leaving (stop): its terminals are ended and nothing will listen here",
        );
        s.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        drop(s);

        // Keep accepting until teardown signals `stopping`: any connection before then is an
        // unwanted reconnect attempt by `g3d attach`.
        for conn in ln.incoming() {
            let Ok(_conn) = conn else { break };
            if stopping_srv.load(Ordering::SeqCst) {
                break;
            }
            reconnects_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut o = Outer::spawn_with(&sock, &["--reconnect-window", "30", "attach", "t"], 80, 24, |cmd, _| {
        scrub_attach_env(cmd);
    });
    o.expect_poll(b"READY", 5);
    send_exit_tx.send(()).unwrap();
    let st = o.wait_exit_event(5);

    stopping.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&sock);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let out = String::from_utf8_lossy(&o.seen);
    assert_eq!(st.code(), Some(0), "g3d attach must exit 0 on ERROR exiting; got {st:?}, output: {out:?}");
    assert_eq!(
        reconnects.load(Ordering::SeqCst),
        0,
        "g3d attach must not reconnect after ERROR exiting; output: {out:?}"
    );
    assert!(out.contains("exiting") && out.contains("(stop)"), "expected exiting notice, got: {out:?}");

    // 2. Regression check against a real scratch daemon receiving `stop`: a live terminal's
    //    `exit` and `closed` events are queued ahead of `ERROR exiting` (server.rs:162), so
    //    `g3d attach` leaves via `Event::Closed` with exit 0 promptly without waiting out its
    //    reconnect window. The direct `ERROR exiting` path is proven by (1) above, and the
    //    redial `ERROR exiting` path by `reconnect_exiting_ends_attach_watch_and_status_cleanly`.
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();
    let mut o = Outer::spawn_with(&d.socket, &["--reconnect-window", "30", "attach", "t"], 80, 24, |cmd, _| {
        scrub_attach_env(cmd);
    });
    o.expect_poll(b"READY", 5);
    let _: Empty = c.request(Op::Stop).unwrap();
    let st = o.wait_exit_event(5);
    assert_eq!(st.code(), Some(0), "g3d attach must exit 0 when scratch daemon stops; got {st:?}");
    assert_eq!(c.next_frame().unwrap_err().code(), Some(code::EXITING));
}

/// When a connection drops and the namespace answers `ERROR exiting` during `start::reconnect`,
/// `g3d attach`, `g3d watch`, and `g3d status --follow` all exit `0` with one exiting message
/// (not exit 1 or a doubled error) and do not redial again. No sleeps.
#[test]
fn reconnect_exiting_ends_attach_watch_and_status_cleanly() {
    use g3d_wire::frame::{self, ty};
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn read_one_frame(s: &mut UnixStream) -> Frame {
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "client closed before expected frame");
            dec.feed(&buf[..n]);
        }
    }

    fn mock_welcome(ns: &str) -> Welcome {
        Welcome {
            proto: PROTO,
            daemon: "g3d-termd/test".into(),
            engine: "mock".into(),
            ns: Some(ns.into()),
            pid: Some(std::process::id()),
            features: DAEMON_FEATURES.map(String::from).to_vec(),
            max_frame: frame::DEFAULT_MAX_FRAME as u64,
            instance: Some("inst-redial-exit".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        }
    }

    // 1. `g3d attach` and `g3d watch`: conn #1 drops after REPAINT, conn #2 answers HELLO with
    //    `ERROR exiting`. Both must exit 0, print one exiting message (no doubled drop error),
    //    and make zero further reconnect attempts.
    for (tag, args) in [("attach", &["attach", "t"][..]), ("watch", &["watch", "t"][..])] {
        let dir = mkdtemp("g3d-rdex");
        let sock = dir.join("termd-rdex.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let (drop_tx, drop_rx) = mpsc::channel::<()>();
        let stopping = Arc::new(AtomicBool::new(false));
        let redials = Arc::new(AtomicUsize::new(0));
        let extra_dials = Arc::new(AtomicUsize::new(0));
        let stopping_srv = stopping.clone();
        let redials_srv = redials.clone();
        let extra_srv = extra_dials.clone();

        let server = std::thread::spawn(move || {
            // Connection #1: HELLO -> WELCOME, subscribe -> REPLY + REPAINT, then bare EOF drop.
            let (mut s, _) = ln.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let mut next = |s: &mut UnixStream| -> Frame {
                loop {
                    if let Some(f) = dec.next_frame().unwrap() {
                        return f;
                    }
                    let n = s.read(&mut buf).unwrap();
                    assert!(n > 0, "client closed before expected frame");
                    dec.feed(&buf[..n]);
                }
            };
            assert_eq!(next(&mut s).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &mock_welcome("redial-test"))).unwrap();
            let req_frame = next(&mut s);
            assert_eq!(req_frame.ty, ty::REQUEST);
            let req: Request = serde_json::from_slice(&req_frame.payload).unwrap();
            let sub_reply = SubscribeReply {
                handle: 1,
                role: Role::Attach,
                seq: 5,
                cols: 80,
                rows: 24,
                transient: None,
                generation: None,
                lease: None,
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_reply }))
                .unwrap();
            let head = RepaintHead { seq: 5, cols: 80, rows: 24, flags: 0 };
            s.write_all(&frame::encode_repaint(1, head, b"READY")).unwrap();
            if drop_rx.recv().is_err() {
                return;
            }
            drop(s);

            // Connection #2: redial -> answer HELLO with `ERROR exiting`.
            let Ok((mut s2, _)) = ln.accept() else { return };
            if stopping_srv.load(Ordering::SeqCst) {
                return;
            }
            redials_srv.fetch_add(1, Ordering::SeqCst);
            assert_eq!(read_one_frame(&mut s2).ty, ty::HELLO);
            let err = WireError::new(
                code::EXITING,
                "the namespace is leaving (stop): its terminals are ended and nothing will listen here",
            );
            s2.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
            drop(s2);

            // Any 3rd connection before teardown is an unwanted extra reconnect attempt.
            for conn in ln.incoming() {
                let Ok(_conn) = conn else { break };
                if stopping_srv.load(Ordering::SeqCst) {
                    break;
                }
                extra_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let mut full_args = vec!["--reconnect-window", "30"];
        full_args.extend_from_slice(args);
        let mut o = Outer::spawn_with(&sock, &full_args, 80, 24, |cmd, _| scrub_attach_env(cmd));
        o.expect_poll(b"READY", 5);
        drop_tx.send(()).unwrap();
        let st = o.wait_exit_event(5);

        stopping.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sock);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let out = String::from_utf8_lossy(&o.seen);
        assert_eq!(st.code(), Some(0), "g3d {tag} must exit 0 when redial answers ERROR exiting; got {st:?}, {out:?}");
        assert_eq!(redials.load(Ordering::SeqCst), 1, "g3d {tag} should redial once after bare EOF");
        assert_eq!(extra_dials.load(Ordering::SeqCst), 0, "g3d {tag} must not redial again after ERROR exiting");
        assert!(out.contains("g3d: exiting:") && out.contains("(stop)"), "g3d {tag} missing exiting notice: {out:?}");
        assert!(
            !out.contains("daemon closed the connection"),
            "g3d {tag} printed doubled drop+exiting message: {out:?}"
        );
    }

    // 2. `g3d status --follow`: conn #1 drops right after StatusFollowReply, conn #2 answers
    //    HELLO with `ERROR exiting` -> exits 0 with a clean exiting notice and no 3rd dial.
    let dir = mkdtemp("g3d-stex");
    let sock = dir.join("termd-stex.sock");
    let ln = UnixListener::bind(&sock).unwrap();
    let stopping = Arc::new(AtomicBool::new(false));
    let redials = Arc::new(AtomicUsize::new(0));
    let extra_dials = Arc::new(AtomicUsize::new(0));
    let stopping_srv = stopping.clone();
    let redials_srv = redials.clone();
    let extra_srv = extra_dials.clone();

    let server = std::thread::spawn(move || {
        let (mut s, _) = ln.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut next = |s: &mut UnixStream| -> Frame {
            loop {
                if let Some(f) = dec.next_frame().unwrap() {
                    return f;
                }
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "client closed before expected frame");
                dec.feed(&buf[..n]);
            }
        };
        assert_eq!(next(&mut s).ty, ty::HELLO);
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &mock_welcome("status-exit"))).unwrap();
        let req_frame = next(&mut s);
        assert_eq!(req_frame.ty, ty::REQUEST);
        let req: Request = serde_json::from_slice(&req_frame.payload).unwrap();
        let body = StatusFollowReply { interval_ms: 250 };
        s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &body })).unwrap();
        drop(s);

        let Ok((mut s2, _)) = ln.accept() else { return };
        if stopping_srv.load(Ordering::SeqCst) {
            return;
        }
        redials_srv.fetch_add(1, Ordering::SeqCst);
        assert_eq!(read_one_frame(&mut s2).ty, ty::HELLO);
        let err = WireError::new(
            code::EXITING,
            "the namespace is leaving (sigterm): its terminals are ended and nothing will listen here",
        );
        s2.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        drop(s2);

        for conn in ln.incoming() {
            let Ok(_conn) = conn else { break };
            if stopping_srv.load(Ordering::SeqCst) {
                break;
            }
            extra_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    let out = cmd
        .arg("--socket")
        .arg(&sock)
        .args(["--reconnect-window", "30", "status", "--follow"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    stopping.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&sock);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "g3d status --follow must exit 0 on redial ERROR exiting; stderr: {err:?}");
    assert_eq!(redials.load(Ordering::SeqCst), 1, "g3d status --follow should redial once");
    assert_eq!(extra_dials.load(Ordering::SeqCst), 0, "g3d status --follow must not redial again after ERROR exiting");
    assert!(err.contains("g3d: exiting:") && err.contains("(sigterm)"), "expected exiting notice, stderr: {err:?}");
}

/// Ownership demotion (`attach --take` when another client takes ownership) exits with a distinct
/// non-zero status (`3`), while a clean `Ctrl-\ Ctrl-\` detach exits `0`. No sleeps.
#[test]
fn attach_demotion_exits_nonzero_and_clean_detach_exits_zero() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "test").unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 80,
            rows: 24,
            ..Default::default()
        }))
        .unwrap();

    // 1. Clean Ctrl-\ Ctrl-\ detach on `attach --take` exits 0.
    let mut owned = Outer::spawn_with(&d.socket, &["attach", "t", "--take"], 80, 24, |cmd, _| {
        scrub_attach_env(cmd);
    });
    owned.expect_poll(b"READY", 5);
    owned.type_(b"\x1c\x1c");
    let st = owned.wait_exit_event(5);
    let out = String::from_utf8_lossy(&owned.seen);
    assert_eq!(st.code(), Some(0), "clean detach with --take must exit 0; output: {out:?}");
    assert!(out.contains("[detached from t]"), "expected detach notice, got: {out:?}");

    // 2. Clean Ctrl-\ Ctrl-\ detach on plain `attach` exits 0.
    let mut plain = Outer::spawn_with(&d.socket, &["attach", "t"], 80, 24, |cmd, _| {
        scrub_attach_env(cmd);
    });
    plain.expect_poll(b"READY", 5);
    plain.type_(b"\x1c\x1c");
    let st = plain.wait_exit_event(5);
    let out = String::from_utf8_lossy(&plain.seen);
    assert_eq!(st.code(), Some(0), "clean detach must exit 0; output: {out:?}");
    assert!(out.contains("[detached from t]"), "expected detach notice, got: {out:?}");

    // 3. Ownership demotion: another client takes ownership -> `attach --take` exits 3 (distinct
    //    from 0 clean detach, 1 operational error, and 2 clap usage error).
    let mut demoted = Outer::spawn_with(&d.socket, &["attach", "t", "--take"], 80, 24, |cmd, _| {
        scrub_attach_env(cmd);
    });
    demoted.expect_poll(b"READY", 5);
    let _: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: Some(100),
            rows: Some(30),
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
    let st = demoted.wait_exit_event(5);
    let out = String::from_utf8_lossy(&demoted.seen);
    assert!(!st.success(), "demotion must not exit 0; output: {out:?}");
    assert_eq!(st.code(), Some(3), "expected distinct demotion exit code 3; got {st:?}, output: {out:?}");
    assert!(out.contains("[another client took t; attach again]"), "expected demotion notice, got: {out:?}");

    // Terminal stays alive at the new owner's size.
    let l = list(&d.socket);
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].cols, l[0].rows), (100, 30));

    // Confirm CLI argument errors exit 2 so demotion's 3 is distinct from 0, 1, and 2.
    let mut bad = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut bad);
    let bad_out = bad.args(["attach", "--no-such-flag", "t"]).output().unwrap();
    assert_eq!(bad_out.status.code(), Some(2), "clap usage errors must exit 2");
}

/// Reads events from a subscribed `Client` until `pred` matches (event-driven via socket read
/// timeout, zero sleeps).
fn wait_event(c: &mut Client, handle: u32, mut pred: impl FnMut(&Event) -> bool) -> Event {
    use g3d_wire::frame::ty;
    let mut seen = Vec::new();
    loop {
        let f = c.next_frame().unwrap_or_else(|e| panic!("wait_event failed ({e}); seen: {seen:?}"));
        if f.ty == ty::EVENT
            && f.stream == handle
            && let Ok(ev) = serde_json::from_slice::<Event>(&f.payload)
        {
            if pred(&ev) {
                return ev;
            }
            seen.push(ev);
        }
    }
}

fn read_mock_frame(s: &mut std::os::unix::net::UnixStream, dec: &mut FrameDecoder) -> Frame {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().unwrap() {
            return f;
        }
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "unexpected EOF reading frame from g3d");
        dec.feed(&buf[..n]);
    }
}

/// `g3d attach --take --restore`:
/// - clean detach (`Ctrl-\ Ctrl-\` and stdin EOF) sends `release`, waits for its `REPLY` before
///   exiting `0`, and restores the previous size and prior owner;
/// - `SIGKILL` of the attach process restores the size and prior owner immediately (event-driven
///   on the `size` event, no timer).
#[test]
fn attach_take_restore_clean_detach_eof_and_sigkill() {
    use g3d_wire::frame::{self, ty};
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-owner").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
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

    // 1. Clean Ctrl-\ Ctrl-\ detach restores size (120x35) and prior owner (wall-owner).
    let mut a = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    a.expect_poll(b"READY", 5);
    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    a.type_(b"\x1c\x1c");
    let st = a.wait_exit_event(5);
    let out = String::from_utf8_lossy(&a.seen);
    assert_eq!(st.code(), Some(0), "clean --take --restore detach must exit 0; output: {out:?}");
    assert!(out.contains("[detached from t]"), "expected detach notice, got: {out:?}");

    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    wait_event(&mut wall, sub.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (120, 35));
    let owner = l[0].owner.as_ref().expect("prior owner reinstated");
    assert_eq!(owner.client, "wall-owner");
    assert!(!owner.transient);

    // 2. Clean stdin EOF detach sends `release` and reinstates prior owner cleanly (exit 0).
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    let mut eof_child = cmd
        .arg("--socket")
        .arg(&d.socket)
        .args(["attach", "t", "--take", "--restore"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let eof_stdin = eof_child.stdin.take().unwrap();
    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    drop(eof_stdin);
    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    let eof_out = eof_child.wait_with_output().unwrap();
    let eof_err = String::from_utf8_lossy(&eof_out.stderr);
    assert_eq!(eof_out.status.code(), Some(0), "stdin EOF detach must exit 0; stderr: {eof_err:?}");
    assert!(eof_err.contains("[detached from t]"), "expected detach notice on EOF, stderr: {eof_err:?}");

    // 3. SIGKILL of `g3d attach --take --restore` restores 120x35 and prior owner immediately.
    let mut killed = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    killed.expect_poll(b"READY", 5);
    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    killed.child.kill().unwrap();
    let _ = killed.child.wait().unwrap();

    wait_event(&mut wall, sub.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    wait_event(&mut wall, sub.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (120, 35));
    let owner = l[0].owner.as_ref().expect("prior owner reinstated after SIGKILL");
    assert_eq!(owner.client, "wall-owner");
    assert!(!owner.transient);

    // 4. Wire ordering: on clean detach, `g3d` waits for the `release` `REPLY` before exiting.
    let dir = mkdtemp("g3d-rel-ord");
    let sock = dir.join("termd-rel.sock");
    let ln = UnixListener::bind(&sock).unwrap();
    let (got_release_tx, got_release_rx) = mpsc::channel::<()>();
    let (send_reply_tx, send_reply_rx) = mpsc::channel::<()>();

    let srv = std::thread::spawn(move || {
        let (mut s, _) = ln.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut dec = FrameDecoder::default();
        let hello = read_mock_frame(&mut s, &mut dec);
        assert_eq!(hello.ty, ty::HELLO);
        let w = Welcome {
            proto: [1, 9],
            daemon: "g3d-termd/test-1.9".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "transient_take".into(), "release".into(), "take_if_vacant".into()],
            max_frame: 1 << 20,
            instance: Some("inst-rel".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();

        let f = read_mock_frame(&mut s, &mut dec);
        assert_eq!(f.ty, ty::REQUEST);
        let req: Request = serde_json::from_slice(&f.payload).unwrap();
        match req.op {
            Op::Subscribe(sub) => {
                assert_eq!(sub.role, Role::Own);
                assert_eq!(sub.transient, Some(true));
                assert_eq!((sub.cols, sub.rows), (Some(48), Some(28)));
            }
            other => panic!("expected Subscribe, got {other:?}"),
        }
        let sr = SubscribeReply {
            handle: 7,
            cols: 48,
            rows: 28,
            seq: 5,
            role: Role::Own,
            transient: Some(true),
            generation: Some(1),
            lease: Some("lease-tok-1".into()),
            owner_seq: None,
            created_at: None,
        };
        s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
        s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY")).unwrap();

        let f = read_mock_frame(&mut s, &mut dec);
        assert_eq!(f.ty, ty::REQUEST);
        let rel_req: Request = serde_json::from_slice(&f.payload).unwrap();
        match rel_req.op {
            Op::Release(r) => {
                assert_eq!(r.handle, 7);
                assert_eq!(r.restore, None);
            }
            other => panic!("expected Release on clean detach, got {other:?}"),
        }
        // Hold the reply until the test verifies g3d has NOT exited yet.
        got_release_tx.send(()).unwrap();
        send_reply_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let rr = ReleaseReply { role: Role::Attach, cols: 120, rows: 35, owner_seq: None };
        s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: rel_req.req, ok: true, body: &rr })).unwrap();
    });

    let mut ord = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    ord.expect_poll(b"READY", 5);
    ord.type_(b"\x1c\x1c");
    got_release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(ord.child.try_wait().unwrap().is_none(), "g3d exited before receiving Release REPLY");
    send_reply_tx.send(()).unwrap();
    let st = ord.wait_exit_event(5);
    assert_eq!(st.code(), Some(0), "g3d must exit 0 after Release REPLY");
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `g3d attach --take --if-vacant`:
/// - when durably or transiently owned: exits `4`, prints owner's client and transient/durable
///   kind, and leaves the terminal size untouched;
/// - when vacant: takes ownership and resizes the terminal.
#[test]
fn attach_take_if_vacant_owned_and_vacant() {
    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-durable").unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub_wall: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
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

    // 1. Durably owned -> exit 4, prints client + durable, size untouched (120x35).
    let mut refused = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--if-vacant"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    let st = refused.wait_exit_event(5);
    let out = String::from_utf8_lossy(&refused.seen);
    assert_eq!(st.code(), Some(4), "expected exit 4 when durably owned; output: {out:?}");
    assert!(out.contains("wall-durable"), "expected owner client in output: {out:?}");
    assert!(out.contains("durable"), "expected durable kind in output: {out:?}");
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (120, 35), "refused --if-vacant must not touch size");

    // 2. Transiently owned -> exit 4, prints client + transient, size untouched (60x30).
    let mut lessee = Client::connect(&d.socket, "viewer-tmp").unwrap();
    let sub_lessee: SubscribeReply = lessee
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: Some(60),
            rows: Some(30),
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
    assert_eq!((sub_lessee.cols, sub_lessee.rows), (60, 30));

    let mut refused2 = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--if-vacant"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    let st = refused2.wait_exit_event(5);
    let out = String::from_utf8_lossy(&refused2.seen);
    assert_eq!(st.code(), Some(4), "expected exit 4 when transiently owned; output: {out:?}");
    assert!(out.contains("viewer-tmp"), "expected transient owner client in output: {out:?}");
    assert!(out.contains("transient"), "expected transient kind in output: {out:?}");
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (60, 30), "refused --if-vacant must not touch transient size");

    // 3. Release transient lease and unsubscribe durable owner -> vacant at 120x35 -> takes!
    let _: ReleaseReply = lessee.request(Op::Release(Release { handle: sub_lessee.handle, restore: None })).unwrap();
    let _: Empty = wall.request(Op::Unsubscribe(HandleOnly { handle: sub_wall.handle })).unwrap();
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (120, 35));
    assert!(l[0].owner.is_none());

    let mut taken = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--if-vacant"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    taken.expect_poll(b"READY", 5);
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (48, 28), "--take --if-vacant must take and resize when vacant");
    assert_eq!(l[0].subscribers.own, 1);

    taken.type_(b"\x1c\x1c");
    assert_eq!(taken.wait_exit_event(5).code(), Some(0));
}

/// Argument errors (`--restore` and `--if-vacant` without `--take`) exit `2`, and against a 1.8
/// daemon (lacking `take_if_vacant`/`transient_take`/`release`):
/// - `--take --if-vacant` exits `2` without sending `subscribe`;
/// - `--take --restore` remembers size from `list` and sends `resize` back on clean detach.
#[test]
fn attach_restore_and_if_vacant_arg_errors_and_1_8_fallback() {
    use g3d_wire::frame::{self, ty};
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    // 1. CLI argument errors (exit 2 via clap).
    for args in [
        &["attach", "t", "--restore"][..],
        &["attach", "t", "--if-vacant"][..],
        &["attach", "t", "--restore", "--if-vacant"][..],
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        let out = cmd.args(args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "g3d {args:?} without --take must exit 2; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Mock 1.8 daemon: `--take --if-vacant` refuses with exit 2 and never sends `subscribe`.
    let dir = mkdtemp("g3d-v18");
    let sock = dir.join("termd-v18.sock");
    let ln = UnixListener::bind(&sock).unwrap();
    let saw_sub_on_if_vacant = Arc::new(AtomicBool::new(false));
    let saw_sub_srv = saw_sub_on_if_vacant.clone();
    let (got_resize_tx, got_resize_rx) = mpsc::channel::<(u16, u16)>();
    let (allow_resize_reply_tx, allow_resize_reply_rx) = mpsc::channel::<()>();

    let srv = std::thread::spawn(move || {
        let welcome_18 = Welcome {
            proto: [1, 8],
            daemon: "g3d-termd/0.1.0-1.8".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "view".into(), "capture".into(), "status".into()],
            max_frame: 1 << 20,
            instance: Some("inst-18".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };

        // Connection 1: `--take --if-vacant` -> client must disconnect right after WELCOME.
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();
            let mut buf = [0u8; 256];
            use std::io::Read;
            if let Ok(n) = s.read(&mut buf)
                && n > 0
            {
                saw_sub_srv.store(true, Ordering::SeqCst);
            }
        }

        // Connection 2: `--take --restore` -> `list` (120x35), `subscribe` (48x28, no transient),
        // then `resize` back to 120x35 on clean detach.
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();

            let f = read_mock_frame(&mut s, &mut dec);
            let list_req: Request = serde_json::from_slice(&f.payload).unwrap();
            assert!(matches!(list_req.op, Op::List), "expected List on 1.8 --restore, got {:?}", list_req.op);
            let list_reply = ListReply {
                terminals: vec![TermInfo {
                    id: "t".into(),
                    handle: 7,
                    pid: 42,
                    argv: vec!["sh".into()],
                    cwd: "/".into(),
                    cols: 120,
                    rows: 35,
                    title: String::new(),
                    label: String::new(),
                    alt: false,
                    seq: 5,
                    created_at: 0,
                    subscribers: SubscriberCounts::default(),
                    owner: None,
                }],
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: list_req.req, ok: true, body: &list_reply }))
                .unwrap();

            let f = read_mock_frame(&mut s, &mut dec);
            let sub_req: Request = serde_json::from_slice(&f.payload).unwrap();
            match sub_req.op {
                Op::Subscribe(sub) => {
                    assert_eq!(sub.role, Role::Own);
                    assert_eq!((sub.cols, sub.rows), (Some(48), Some(28)));
                    assert_eq!(sub.transient, None, "must not send transient to 1.8 daemon");
                    assert_eq!(sub.if_vacant, None);
                    assert_eq!(sub.lease, None);
                }
                other => panic!("expected Subscribe, got {other:?}"),
            }
            let sr = SubscribeReply {
                handle: 7,
                cols: 48,
                rows: 28,
                seq: 5,
                role: Role::Own,
                transient: None,
                generation: None,
                lease: None,
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: sub_req.req, ok: true, body: &sr })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();

            let f = read_mock_frame(&mut s, &mut dec);
            let rz_req: Request = serde_json::from_slice(&f.payload).unwrap();
            match rz_req.op {
                Op::Resize(rz) => {
                    assert_eq!(rz.handle, 7);
                    got_resize_tx.send((rz.cols, rz.rows)).unwrap();
                }
                other => panic!("expected fallback Resize on 1.8 clean detach, got {other:?}"),
            }
            allow_resize_reply_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: rz_req.req, ok: true, body: &Empty {} }))
                .unwrap();
        }
    });

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    let out = cmd.arg("--socket").arg(&sock).args(["attach", "t", "--take", "--if-vacant"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "--if-vacant against 1.8 daemon must exit 2; stderr: {err:?}");
    assert!(err.contains("--if-vacant") && err.contains("1.9"), "expected 1.9 notice, stderr: {err:?}");
    assert!(!saw_sub_on_if_vacant.load(Ordering::SeqCst), "must not send subscribe to 1.8 daemon on --if-vacant");

    let mut fb = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    fb.expect_poll(b"READY", 5);
    fb.type_(b"\x1c\x1c");
    let restored_size = got_resize_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(restored_size, (120, 35), "1.8 --restore fallback must resize back to pre-take size");
    assert!(fb.child.try_wait().unwrap().is_none(), "g3d exited before 1.8 fallback Resize REPLY");
    allow_resize_reply_tx.send(()).unwrap();
    assert_eq!(fb.wait_exit_event(5).code(), Some(0));

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reconnect behavior for `g3d attach --take --restore`:
/// - same generation (dropped socket): recalls the transient lease with the stored `lease` token
///   and preserves `pre_lease_size` and `prior_owner`;
/// - changed generation (brain restart): keeps `attach` without re-taking and reports on stderr
///   that the transient lease ended.
#[test]
fn attach_take_restore_reconnect_same_gen_recall_and_diff_gen_end() {
    use g3d_wire::frame::ty;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc;

    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-a").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub_wall: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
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

    // 1. Same-generation reconnect recall through a bidirectional Unix-socket splice proxy.
    let pdir = mkdtemp("g3d-proxy");
    let psock = pdir.join("termd-proxy.sock");
    let ln = UnixListener::bind(&psock).unwrap();
    let real_sock = d.socket.clone();
    let (drop_conn1_tx, drop_conn1_rx) = mpsc::channel::<()>();
    let (allow_conn2_tx, allow_conn2_rx) = mpsc::channel::<()>();
    let (tokens_tx, tokens_rx) = mpsc::channel::<(Option<String>, Option<String>, Option<String>)>();

    let proxy = std::thread::spawn(move || {
        // Splices `a <-> b` while optionally snooping the first `Subscribe` request (`c2s`) and
        // first `SubscribeReply` (`s2c`).
        fn splice(
            client: UnixStream,
            daemon: UnixStream,
            want_sub_req: bool,
        ) -> (std::thread::JoinHandle<Option<String>>, std::thread::JoinHandle<Option<String>>) {
            let mut c_r = client.try_clone().unwrap();
            let mut d_w = daemon.try_clone().unwrap();
            let t_c2s = std::thread::spawn(move || {
                let mut dec = FrameDecoder::default();
                let mut req_lease = None;
                let mut buf = [0u8; 8192];
                while let Ok(n) = c_r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if want_sub_req && req_lease.is_none() {
                        dec.feed(&buf[..n]);
                        while let Ok(Some(f)) = dec.next_frame() {
                            if f.ty == ty::REQUEST
                                && let Ok(Request { op: Op::Subscribe(sub), .. }) = serde_json::from_slice(&f.payload)
                            {
                                req_lease = sub.lease;
                            }
                        }
                    }
                    if d_w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = d_w.shutdown(Shutdown::Both);
                req_lease
            });

            let mut d_r = daemon;
            let mut c_w = client;
            let t_s2c = std::thread::spawn(move || {
                let mut dec = FrameDecoder::default();
                let mut reply_lease = None;
                let mut buf = [0u8; 8192];
                while let Ok(n) = d_r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if reply_lease.is_none() {
                        dec.feed(&buf[..n]);
                        while let Ok(Some(f)) = dec.next_frame() {
                            if f.ty == ty::REPLY
                                && let Ok(sr) = serde_json::from_slice::<SubscribeReply>(&f.payload)
                                && sr.lease.is_some()
                            {
                                reply_lease = sr.lease;
                            }
                        }
                    }
                    if c_w.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = c_w.shutdown(Shutdown::Both);
                reply_lease
            });
            (t_c2s, t_s2c)
        }

        // Conn 1: forward until test signals drop.
        let (c1, _) = ln.accept().unwrap();
        let d1 = UnixStream::connect(&real_sock).unwrap();
        let c1_kill = c1.try_clone().unwrap();
        let d1_kill = d1.try_clone().unwrap();
        let (t1_c2s, t1_s2c) = splice(c1, d1, false);
        drop_conn1_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let _ = c1_kill.shutdown(Shutdown::Both);
        let _ = d1_kill.shutdown(Shutdown::Both);
        let _ = t1_c2s.join().unwrap();
        let conn1_reply_lease = t1_s2c.join().unwrap();

        // Wait until test confirms termd processed conn 1's EOF restore and saved `last_lease`.
        allow_conn2_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        // Conn 2: accept g3d's automatic redial and splice to the same generation-1 daemon.
        let (c2, _) = ln.accept().unwrap();
        let d2 = UnixStream::connect(&real_sock).unwrap();
        let (t2_c2s, t2_s2c) = splice(c2, d2, true);
        let conn2_req_lease = t2_c2s.join().unwrap();
        let conn2_reply_lease = t2_s2c.join().unwrap();
        let _ = tokens_tx.send((conn1_reply_lease, conn2_req_lease, conn2_reply_lease));
    });

    let mut a = Outer::spawn_with(
        &psock,
        &["--reconnect-window", "15", "attach", "t", "--take", "--restore"],
        48,
        28,
        |cmd, _| scrub_attach_env(cmd),
    );
    a.expect_poll(b"READY", 5);
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    // Drop proxy conn 1 -> termd restores 120x35 + wall-a immediately and saves last_lease.
    drop_conn1_tx.send(()).unwrap();
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));

    // Let g3d's automatic redial connect to the same generation -> recalls the transient lease.
    allow_conn2_tx.send(()).unwrap();
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    // Clean detach after recall still restores 120x35 + prior owner wall-a and exits 0.
    a.type_(b"\x1c\x1c");
    assert_eq!(a.wait_exit_event(5).code(), Some(0));
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));

    let (tok1, req_tok2, rep_tok2) = tokens_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(tok1.is_some(), "conn 1 must receive a transient lease token");
    assert_eq!(req_tok2, tok1, "same-gen reconnect must send stored lease token on subscribe");
    assert_eq!(rep_tok2, tok1, "daemon must recall the exact lease token (not a fresh take)");
    proxy.join().unwrap();
    let _ = std::fs::remove_dir_all(&pdir);
    drop(wall);

    // 2. Generation change (brain SIGKILL: generation 1 -> 2): g3d reconnects as `attach` (does
    //    not re-take ownership), queues the lease-ended notice (never garbling raw mode), stays
    //    interactive, and prints the notice cleanly after leaving raw mode on detach.
    let mut b = Outer::spawn_with(
        &d.socket,
        &["--reconnect-window", "15", "attach", "t", "--take", "--restore"],
        48,
        28,
        |cmd, _| scrub_attach_env(cmd),
    );
    b.expect_poll(b"READY", 5);
    let mut check1 = Client::connect(&d.socket, "check1").unwrap();
    check1.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    assert_eq!(check1.welcome.generation, Some(1));
    let instance = check1.welcome.instance.clone();
    let old_brain = check1.welcome.pid.unwrap() as i32;
    let l1 = list(&d.socket);
    assert_eq!((l1[0].cols, l1[0].rows), (48, 28));
    assert_eq!(l1[0].subscribers.own, 1);

    unsafe { libc::kill(old_brain, libc::SIGKILL) };
    // Blocking read until EOF proves the old brain exited before we redial generation 2.
    assert!(check1.next_frame().is_err());
    drop(check1);

    let mut probe = match g3d::start::reconnect(
        &g3d::start::Target::Socket(d.socket.clone()),
        "probe-gen2",
        false,
        instance.as_deref(),
        Duration::from_secs(15),
    ) {
        g3d::start::Reconnect::Connected(c) => *c,
        other => panic!(
            "expected reconnect to generation 2, got {}",
            match other {
                g3d::start::Reconnect::Exiting(e) => format!("exiting: {e}"),
                g3d::start::Reconnect::Failed(e) => format!("failed: {e}"),
                g3d::start::Reconnect::Connected(_) => unreachable!(),
            }
        ),
    };
    assert_eq!(probe.welcome.generation, Some(2), "brain must have restarted on generation 2");
    let sp: SubscribeReply = probe
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Attach,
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
    probe.input(sp.handle, b"GEN2_CRASH\r").unwrap();
    let _: Empty = probe.request(Op::Unsubscribe(HandleOnly { handle: sp.handle })).unwrap();
    drop(probe);

    // Seeing GEN2_CRASH on `b` proves `b` finished reconnecting onto generation 2 (either via
    // generation 2's REPAINT or live OUTPUT) and swapped its writer stream.
    b.expect_poll(b"GEN2_CRASH", 15);
    assert!(
        !String::from_utf8_lossy(&b.seen).contains("transient lease ended"),
        "lease-ended notice must be queued until leaving raw mode, not printed mid-screen: {:?}",
        String::from_utf8_lossy(&b.seen)
    );

    let l2 = list(&d.socket);
    assert_eq!(l2[0].subscribers.own, 0, "g3d must not re-take ownership after generation changed");
    assert_eq!(l2[0].subscribers.attach, 1, "g3d must keep attach role after generation changed");

    b.type_(b"STILL_ALIVE\r");
    b.expect_poll(b"STILL_ALIVE", 5);
    b.type_(b"\x1c\x1c");
    assert_eq!(b.wait_exit_event(5).code(), Some(0));
    let final_out = String::from_utf8_lossy(&b.seen);
    assert!(
        final_out.contains("transient lease ended"),
        "queued lease-ended notice must print after leaving raw mode: {final_out:?}"
    );
}

/// Planned and failed `g3d upgrade` under `g3d attach --take --restore`:
/// - On a failed upgrade (`Cut` + `Resume`), `EVENT role { role: "attach", reason: "upgrade" }`
///   leaves the lessee attached as `attach` (does NOT exit `3`), queues the lease-ended notice
///   (no raw-mode screen garble), restores the prior size/owner, keeps the session interactive,
///   and prints the queued notice after leaving raw mode at exit.
/// - On a planned `g3d upgrade` (generation 1 -> 2), the lessee does NOT exit `3` at cut, rides
///   `ERROR restart` onto generation 2 as `attach` at the restored size, keeps going
///   interactively, and prints the queued lease-ended notice cleanly on detach.
#[test]
fn attach_take_restore_planned_and_failed_upgrade() {
    use g3d_wire::frame::ty;
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-a").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub_wall: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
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

    // 1. Failed upgrade (`Cut` runs, then holder check exits 1 -> `Resume` + `UpgradeFailed`).
    let mut a = Outer::spawn_with(
        &d.socket,
        &["--reconnect-window", "15", "attach", "t", "--take", "--restore"],
        48,
        28,
        |cmd, _| scrub_attach_env(cmd),
    );
    a.expect_poll(b"READY", 5);
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    let termd_bin = PathBuf::from(env!("CARGO_BIN_EXE_g3d")).with_file_name("g3d-termd");
    let state = d.dir.join("fail-upg.state");
    let wrapper = d.dir.join("fail-upg.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exec '{}' \"$@\"\nfi\nexit 1\n",
            state.display(),
            state.display(),
            termd_bin.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut asker = Client::connect(&d.socket, "asker").unwrap();
    asker.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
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

    // Wall A regains ownership at 120x35; lessee stays attached as `attach`, does NOT print in
    // raw mode mid-screen, stays interactive, and prints the notice cleanly on detach.
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));
    a.type_(b"AFTER_FAIL\r");
    a.expect_poll(b"AFTER_FAIL", 5);
    assert!(a.child.try_wait().unwrap().is_none(), "failed upgrade must not exit g3d attach --take --restore");
    assert!(
        !String::from_utf8_lossy(&a.seen).contains("transient lease ended"),
        "failed-upgrade lease-ended notice must not garble raw mode mid-screen: {:?}",
        String::from_utf8_lossy(&a.seen)
    );
    let l = list(&d.socket);
    assert_eq!((l[0].cols, l[0].rows), (120, 35));
    assert_eq!((l[0].subscribers.own, l[0].subscribers.attach), (1, 1));
    a.type_(b"\x1c\x1c");
    assert_eq!(a.wait_exit_event(5).code(), Some(0));
    let a_out = String::from_utf8_lossy(&a.seen);
    assert!(
        a_out.contains("transient lease ended"),
        "queued lease-ended notice must print after leaving raw mode on failed-upgrade detach: {a_out:?}"
    );
    drop(asker);

    // 2. Planned `g3d upgrade` (generation 1 -> 2): lessee does not exit 3, rides `ERROR restart`
    //    onto generation 2 as `attach` at the restored 120x35 size, keeps going interactively,
    //    and prints the queued notice cleanly after leaving raw mode on detach.
    let mut b = Outer::spawn_with(
        &d.socket,
        &["--reconnect-window", "15", "attach", "t", "--take", "--restore"],
        48,
        28,
        |cmd, _| scrub_attach_env(cmd),
    );
    b.expect_poll(b"READY", 5);
    wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
    wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

    let mut upg_cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut upg_cmd);
    let upg_out = upg_cmd.arg("--socket").arg(&d.socket).arg("upgrade").output().unwrap();
    assert!(
        upg_out.status.success(),
        "g3d upgrade failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&upg_out.stdout),
        String::from_utf8_lossy(&upg_out.stderr)
    );
    drop(wall);

    // Send a generation-2 marker via a fresh client: `b` receives it either inside generation 2's
    // REPAINT or as live OUTPUT, proving `b` finished reconnecting and swapped its writer stream.
    let mut probe = Client::connect(&d.socket, "probe-gen2").unwrap();
    assert_eq!(probe.welcome.generation, Some(2));
    let sp: SubscribeReply = probe
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Attach,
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
    probe.input(sp.handle, b"GEN2_UPG\r").unwrap();
    let _: Empty = probe.request(Op::Unsubscribe(HandleOnly { handle: sp.handle })).unwrap();
    drop(probe);

    b.expect_poll(b"GEN2_UPG", 10);
    assert!(
        !String::from_utf8_lossy(&b.seen).contains("transient lease ended"),
        "planned-upgrade lease-ended notice must not print mid-screen in raw mode: {:?}",
        String::from_utf8_lossy(&b.seen)
    );
    b.type_(b"ON_GEN_2\r");
    b.expect_poll(b"ON_GEN_2", 10);
    assert!(b.child.try_wait().unwrap().is_none(), "planned upgrade must not exit g3d attach --take --restore");

    let l2 = list(&d.socket);
    assert_eq!((l2[0].cols, l2[0].rows), (120, 35), "pre-lease size must stay restored on generation 2");
    assert_eq!((l2[0].subscribers.own, l2[0].subscribers.attach), (0, 1), "lessee must stay attach on generation 2");

    b.type_(b"\x1c\x1c");
    assert_eq!(b.wait_exit_event(5).code(), Some(0));
    let b_out = String::from_utf8_lossy(&b.seen);
    assert!(
        b_out.contains("transient lease ended"),
        "queued lease-ended notice must print after leaving raw mode on planned-upgrade detach: {b_out:?}"
    );
}

/// Event-driven clean detach (no timers):
/// - 1.8 `--take --restore` fallback: if the connection drops (EOF) or the daemon refuses the
///   fallback `resize` reply, `g3d` wakes immediately on the event, reports that the pre-take
///   size could not be restored, and exits `1`.
/// - 1.9 `--take --restore`: if the connection drops (EOF) while waiting for `release`'s reply,
///   `g3d` wakes immediately on EOF and exits `0` (1.9 EOF restore already handled it).
#[test]
fn attach_clean_detach_connection_drop_and_1_8_restore_failure() {
    use g3d_wire::frame::{self, ty};
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    let dir = mkdtemp("g3d-det-ev");
    let sock = dir.join("termd-det.sock");
    let ln = UnixListener::bind(&sock).unwrap();

    let srv = std::thread::spawn(move || {
        let welcome_18 = Welcome {
            proto: [1, 8],
            daemon: "g3d-termd/0.1.0-1.8".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "view".into(), "capture".into(), "status".into()],
            max_frame: 1 << 20,
            instance: Some("inst-18-det".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        let list_reply = ListReply {
            terminals: vec![TermInfo {
                id: "t".into(),
                handle: 7,
                pid: 42,
                argv: vec!["sh".into()],
                cwd: "/".into(),
                cols: 120,
                rows: 35,
                title: String::new(),
                label: String::new(),
                alt: false,
                seq: 5,
                created_at: 0,
                subscribers: SubscriberCounts::default(),
                owner: None,
            }],
        };
        let sub_reply_18 = SubscribeReply {
            handle: 7,
            cols: 48,
            rows: 28,
            seq: 5,
            role: Role::Own,
            transient: None,
            generation: None,
            lease: None,
            owner_seq: None,
            created_at: None,
        };

        // Conn 1: 1.8 fallback `resize` followed by immediate EOF (connection drop before reply).
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();

            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::List));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &list_reply }))
                .unwrap();

            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_reply_18 }))
                .unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();

            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            // Drop socket without replying!
        }

        // Conn 2: 1.8 fallback `resize` refused with `too_large` (`ok: false`).
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();

            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::List));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &list_reply }))
                .unwrap();

            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_reply_18 }))
                .unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();

            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            let err = ReplyErr {
                req: rz.req,
                ok: false,
                error: WireError::new(code::TOO_LARGE, "emulator refused restore size"),
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &err)).unwrap();
        }

        // Conn 3: 1.9 transient `release` followed by immediate EOF (1.9 EOF restores -> exit 0).
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            let welcome_19 = Welcome {
                proto: [1, 9],
                daemon: "g3d-termd/test-1.9".into(),
                engine: "test".into(),
                ns: Some("test".into()),
                pid: Some(1),
                features: vec!["raw".into(), "transient_take".into(), "release".into(), "take_if_vacant".into()],
                max_frame: 1 << 20,
                instance: Some("inst-19-det".into()),
                generation: Some(1),
                holder: None,
                conn: None,
            };
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_19)).unwrap();

            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            let sr = SubscribeReply {
                handle: 7,
                cols: 48,
                rows: 28,
                seq: 5,
                role: Role::Own,
                transient: Some(true),
                generation: Some(1),
                lease: Some("tok-eof".into()),
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();

            let rel: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rel.op, Op::Release(Release { handle: 7, restore: None })));
            // Drop socket without replying: 1.9 EOF restores -> g3d exits 0 immediately.
        }
    });

    // 1. 1.8 fallback EOF before resize reply -> exit 1 with restore failure message.
    let mut c1 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    c1.expect_poll(b"READY", 5);
    c1.type_(b"\x1c\x1c");
    let st1 = c1.wait_exit_event(5);
    let out1 = String::from_utf8_lossy(&c1.seen);
    assert_eq!(st1.code(), Some(1), "1.8 fallback EOF during resize must exit 1; output: {out1:?}");
    assert!(out1.contains("could not restore 120x35"), "expected restore-failed message, got: {out1:?}");

    // 2. 1.8 fallback resize refused -> exit 1 with restore failure message.
    let mut c2 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    c2.expect_poll(b"READY", 5);
    c2.type_(b"\x1c\x1c");
    let st2 = c2.wait_exit_event(5);
    let out2 = String::from_utf8_lossy(&c2.seen);
    assert_eq!(st2.code(), Some(1), "1.8 fallback refused resize must exit 1; output: {out2:?}");
    assert!(out2.contains("could not restore 120x35"), "expected restore-failed message, got: {out2:?}");

    // 3. 1.9 transient release EOF -> exit 0 immediately.
    let mut c3 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    c3.expect_poll(b"READY", 5);
    c3.type_(b"\x1c\x1c");
    let st3 = c3.wait_exit_event(5);
    let out3 = String::from_utf8_lossy(&c3.seen);
    assert_eq!(st3.code(), Some(0), "1.9 transient EOF during release must exit 0; output: {out3:?}");
    assert!(out3.contains("[detached from t]"), "expected detach notice, got: {out3:?}");

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// While waiting for a clean-detach `release` (1.9) or fallback `resize` (1.8) reply from a daemon
/// that keeps the connection open without answering, `g3d attach` keeps reading stdin so a second
/// `Ctrl-\ Ctrl-\` or stdin EOF immediately ends the wait:
/// - exits `0` on 1.9 (connection EOF restores immediately);
/// - exits `1` on the 1.8 fallback, saying the restore was not confirmed.
#[test]
fn attach_clean_detach_second_chord_and_stdin_eof_abort_hung_wait() {
    use g3d_wire::frame::{self, ty};
    use rustix::termios::LocalModes;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    let dir = mkdtemp("g3d-det-abort");
    let sock = dir.join("termd-det.sock");
    let ln = UnixListener::bind(&sock).unwrap();

    let (req_tx, req_rx) = mpsc::channel::<&'static str>();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let srv = std::thread::spawn(move || {
        let welcome_19 = Welcome {
            proto: [1, 9],
            daemon: "g3d-termd/test-1.9".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "transient_take".into(), "release".into(), "take_if_vacant".into()],
            max_frame: 1 << 20,
            instance: Some("inst-19-hang".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        let welcome_18 = Welcome {
            proto: [1, 8],
            daemon: "g3d-termd/test-1.8".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "view".into(), "capture".into(), "status".into()],
            max_frame: 1 << 20,
            instance: Some("inst-18-hang".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        let list_reply = ListReply {
            terminals: vec![TermInfo {
                id: "t".into(),
                handle: 7,
                pid: 42,
                argv: vec!["sh".into()],
                cwd: "/".into(),
                cols: 120,
                rows: 35,
                title: String::new(),
                label: String::new(),
                alt: false,
                seq: 5,
                created_at: 0,
                subscribers: SubscriberCounts::default(),
                owner: None,
            }],
        };

        let serve_hung_19 = |ln: &UnixListener, tag: &'static str| {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_19)).unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            let sr = SubscribeReply {
                handle: 7,
                cols: 48,
                rows: 28,
                seq: 5,
                role: Role::Own,
                transient: Some(true),
                generation: Some(1),
                lease: Some("tok-hang".into()),
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();
            let rel: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rel.op, Op::Release(Release { handle: 7, restore: None })));
            // Signal test that `release` arrived, then keep the socket open WITHOUT replying.
            req_tx.send(tag).unwrap();
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        };

        let serve_hung_18 = |ln: &UnixListener, tag: &'static str| {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::List));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &list_reply }))
                .unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            let sr = SubscribeReply {
                handle: 7,
                cols: 48,
                rows: 28,
                seq: 5,
                role: Role::Own,
                transient: None,
                generation: None,
                lease: None,
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();
            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            // Signal test that fallback `resize` arrived, then keep socket open WITHOUT replying.
            req_tx.send(tag).unwrap();
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        };

        serve_hung_19(&ln, "chord-19");
        serve_hung_18(&ln, "chord-18");
        serve_hung_19(&ln, "eof-19");
        serve_hung_18(&ln, "eof-18");
    });

    // 1. 1.9 + second Ctrl-\ Ctrl-\ on a hung daemon -> exits 0, cooked mode restored.
    let mut c1 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    c1.expect_poll(b"READY", 5);
    c1.type_(b"\x1c\x1c");
    assert_eq!(req_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "chord-19");
    c1.type_(b"\x1c\x1c");
    let st1 = c1.wait_exit_event(5);
    let m1 = rustix::termios::tcgetattr(&c1.master).unwrap().local_modes;
    done_tx.send(()).unwrap();
    let out1 = String::from_utf8_lossy(&c1.seen);
    assert_eq!(st1.code(), Some(0), "1.9 second detach chord must exit 0; output: {out1:?}");
    assert!(m1.contains(LocalModes::ICANON | LocalModes::ECHO), "tty must be restored: {m1:?}");
    assert!(out1.contains("[detached from t]"), "expected detach notice: {out1:?}");

    // 2. 1.8 fallback + second Ctrl-\ Ctrl-\ on a hung daemon -> exits 1, cooked mode restored.
    let mut c2 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    c2.expect_poll(b"READY", 5);
    c2.type_(b"\x1c\x1c");
    assert_eq!(req_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "chord-18");
    c2.type_(b"\x1c\x1c");
    let st2 = c2.wait_exit_event(5);
    let m2 = rustix::termios::tcgetattr(&c2.master).unwrap().local_modes;
    done_tx.send(()).unwrap();
    let out2 = String::from_utf8_lossy(&c2.seen);
    assert_eq!(st2.code(), Some(1), "1.8 second detach chord must exit 1; output: {out2:?}");
    assert!(m2.contains(LocalModes::ICANON | LocalModes::ECHO), "tty must be restored: {m2:?}");
    assert!(
        out2.contains("120x35") && out2.contains("not confirmed"),
        "expected unconfirmed-restore error, got: {out2:?}"
    );

    // Helper for piped-stdin EOF abort while waiting for detach reply.
    let run_piped_eof = |want_tag: &'static str| -> (Option<i32>, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.arg("--socket")
            .arg(&sock)
            .args(["attach", "t", "--take", "--restore"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 256];
        while !got.windows(5).any(|w| w == b"READY") {
            let n = stdout.read(&mut b).unwrap();
            assert!(n > 0, "stdout closed before READY");
            got.extend_from_slice(&b[..n]);
        }
        stdin.write_all(b"\x1c\x1c").unwrap();
        stdin.flush().unwrap();
        assert_eq!(req_rx.recv_timeout(Duration::from_secs(5)).unwrap(), want_tag);
        // Close stdin (EOF) while the detach reply is still pending.
        drop(stdin);
        let mut err_buf = String::new();
        stderr.read_to_string(&mut err_buf).unwrap();
        let st = child.wait().unwrap();
        done_tx.send(()).unwrap();
        (st.code(), err_buf)
    };

    // 3. 1.9 + stdin EOF while waiting -> exits 0.
    let (code3, err3) = run_piped_eof("eof-19");
    assert_eq!(code3, Some(0), "1.9 stdin EOF while waiting must exit 0; stderr: {err3:?}");
    assert!(err3.contains("[detached from t]"), "expected detach notice: {err3:?}");

    // 4. 1.8 fallback + stdin EOF while waiting -> exits 1 with unconfirmed-restore error.
    let (code4, err4) = run_piped_eof("eof-18");
    assert_eq!(code4, Some(1), "1.8 stdin EOF while waiting must exit 1; stderr: {err4:?}");
    assert!(
        err4.contains("120x35") && err4.contains("not confirmed"),
        "expected unconfirmed-restore error, got: {err4:?}"
    );

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stdout write error in `g3d attach`'s output thread must exit through `leave()` (restoring the
/// tty if raw mode is active, printing any queued lease-ended notices, and reporting the stdout
/// error on stderr) rather than calling `std::process::exit(1)` directly.
///
/// Uses a `UnixStream::pair()` whose peer end has `shutdown(Shutdown::Both)` called before spawn:
/// `shutdown` acts on the kernel socket object (independent of fd refcounts), so every non-empty
/// stdout write fails deterministically with `EPIPE` on every Unix even if a sibling parallel test
/// forks while the test runs.
#[test]
fn attach_stdout_write_error_goes_through_leave() {
    use g3d_wire::frame::{self, ty};
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = mkdtemp("g3d-stdout-err");
    let sock = dir.join("termd-out.sock");
    let ln = UnixListener::bind(&sock).unwrap();

    let srv = std::thread::spawn(move || {
        let (mut s, _) = ln.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut dec = FrameDecoder::default();
        assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
        let welcome = Welcome {
            proto: [1, 9],
            daemon: "g3d-termd/test-1.9".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "transient_take".into(), "release".into(), "take_if_vacant".into()],
            max_frame: 1 << 20,
            instance: Some("inst-out".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome)).unwrap();
        let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
        assert!(matches!(req.op, Op::Subscribe(_)));
        let sr = SubscribeReply {
            handle: 7,
            cols: 48,
            rows: 28,
            seq: 5,
            role: Role::Own,
            transient: Some(true),
            generation: Some(1),
            lease: Some("tok-out".into()),
            owner_seq: None,
            created_at: None,
        };
        s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
        // Empty REPAINT produces no stdout write, so `EVENT role` runs first and queues the
        // lease-ended notice before the non-empty OUTPUT triggers a deterministic EPIPE on fd 1.
        s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"")).unwrap();
        s.write_all(&frame::encode_json(
            ty::EVENT,
            7,
            &Event::Role { role: Role::Attach, reason: Some("upgrade".into()) },
        ))
        .unwrap();
        let _ = s.write_all(&frame::encode_output(7, 6, b"EPIPE_TRIGGER"));
        // Keep the socket open until `g3d` exits on the stdout write error (no EOF race).
        let mut b = [0u8; 64];
        let _ = s.read(&mut b);
    });

    let (peer, broken_stdout) = UnixStream::pair().unwrap();
    peer.shutdown(Shutdown::Both).unwrap();
    drop(peer);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    cmd.arg("--socket")
        .arg(&sock)
        .args(["attach", "t", "--take", "--restore"])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(broken_stdout)))
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    let _stdin = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();

    let mut err_text = String::new();
    stderr.read_to_string(&mut err_text).unwrap();
    let st = child.wait().unwrap();
    assert_eq!(st.code(), Some(1), "stdout write error must exit 1; stderr: {err_text:?}");
    assert!(
        err_text.contains("transient lease ended"),
        "stdout write error must flush queued notices via leave(); stderr: {err_text:?}"
    );
    assert!(err_text.contains("g3d: stdout:"), "stdout write error must print error via leave(); stderr: {err_text:?}");

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `SIGTERM` and `SIGHUP` on `g3d attach` go through clean detach and `leave()` (restoring cooked
/// mode and printing queued notices):
/// - 1.9 daemon: both `SIGTERM` (waits for `release` reply) and `SIGHUP` (exits without waiting;
///   connection EOF restores) restore size + prior owner, restore cooked tty mode, and exit `0`.
/// - 1.8 fallback: `SIGTERM` sends restore resize and waits for its reply (`0` on ok, `1` on
///   refusal, `1` unconfirmed on a second `SIGTERM`); `SIGHUP` sends the restore resize first and
///   exits `1` (unconfirmed) immediately without waiting.
/// - `SIGTERM` after a queued lease-ended notice prints the notice cleanly through `leave()`.
#[test]
fn attach_sigterm_and_sighup_clean_detach_through_leave() {
    use g3d_wire::frame::{self, ty};
    use rustix::termios::LocalModes;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    // Part 1: Real 1.9 daemon with prior owner `wall-a` at 120x35.
    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-a").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "t".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub_wall: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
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

    for (sig, label) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGHUP, "SIGHUP")] {
        let mut a = Outer::spawn_with(&d.socket, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
            scrub_attach_env(cmd);
        });
        a.expect_poll(b"READY", 5);
        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
        wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 48, rows: 28, .. }));

        let before = rustix::termios::tcgetattr(&a.master).unwrap().local_modes;
        assert!(!before.contains(LocalModes::ICANON), "{label}: expected raw mode while attached: {before:?}");

        unsafe { libc::kill(a.child.id() as i32, sig) };
        let st = a.wait_exit_event(5);
        let after = rustix::termios::tcgetattr(&a.master).unwrap().local_modes;
        let out = String::from_utf8_lossy(&a.seen);
        assert_eq!(
            st.code(),
            Some(0),
            "1.9 {label} must clean-detach with exit 0 (not signal); status={st:?}, out={out:?}"
        );
        assert!(
            after.contains(LocalModes::ICANON | LocalModes::ECHO),
            "1.9 {label} must restore cooked mode: {after:?}"
        );
        assert!(out.contains("[detached from t]"), "1.9 {label} missing detach message: {out:?}");

        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
        wait_event(&mut wall, sub_wall.handle, |e| matches!(e, Event::Size { cols: 120, rows: 35, .. }));
    }
    drop(wall);
    drop(d);

    // Part 2: Mock 1.8 & 1.9 daemon covering 1.8 SIGTERM (ok + refused), 1.8 SIGHUP (sends
    // resize-back without waiting for a reply), and SIGTERM flushing queued notices via leave().
    let dir = mkdtemp("g3d-sig-mock");
    let sock = dir.join("termd-sig.sock");
    let ln = UnixListener::bind(&sock).unwrap();
    let (hup_rz_tx, hup_rz_rx) = mpsc::channel::<()>();
    let (hup_done_tx, hup_done_rx) = mpsc::channel::<()>();
    let (term2_rz_tx, term2_rz_rx) = mpsc::channel::<()>();
    let (term2_done_tx, term2_done_rx) = mpsc::channel::<()>();

    let srv = std::thread::spawn(move || {
        let welcome_18 = Welcome {
            proto: [1, 8],
            daemon: "g3d-termd/test-1.8".into(),
            engine: "test".into(),
            ns: Some("test".into()),
            pid: Some(1),
            features: vec!["raw".into(), "view".into(), "capture".into(), "status".into()],
            max_frame: 1 << 20,
            instance: Some("inst-18-sig".into()),
            generation: Some(1),
            holder: None,
            conn: None,
        };
        let list_reply = ListReply {
            terminals: vec![TermInfo {
                id: "t".into(),
                handle: 7,
                pid: 42,
                argv: vec!["sh".into()],
                cwd: "/".into(),
                cols: 120,
                rows: 35,
                title: String::new(),
                label: String::new(),
                alt: false,
                seq: 5,
                created_at: 0,
                subscribers: SubscriberCounts::default(),
                owner: None,
            }],
        };
        let sub_18 = SubscribeReply {
            handle: 7,
            cols: 48,
            rows: 28,
            seq: 5,
            role: Role::Own,
            transient: None,
            generation: None,
            lease: None,
            owner_seq: None,
            created_at: None,
        };

        let handshake_18 = |ln: &UnixListener| {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_18)).unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::List));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &list_reply }))
                .unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_18 })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();
            (s, dec)
        };

        // 2a-i: 1.8 SIGTERM with ok: true resize reply.
        {
            let (mut s, mut dec) = handshake_18(&ln);
            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: rz.req, ok: true, body: &Empty {} }))
                .unwrap();
        }

        // 2a-ii: 1.8 SIGTERM with refused resize reply -> exit 1.
        {
            let (mut s, mut dec) = handshake_18(&ln);
            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            let err = ReplyErr { req: rz.req, ok: false, error: WireError::new(code::TOO_LARGE, "refused on sigterm") };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &err)).unwrap();
        }

        // 2b: 1.8 SIGHUP -> g3d sends fallback Resize(120, 35) first and exits 1 (unconfirmed)
        // WITHOUT waiting for a reply (keep socket open with no reply until g3d has exited!).
        {
            let (mut s, mut dec) = handshake_18(&ln);
            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            hup_rz_tx.send(()).unwrap();
            hup_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        // 2b-ii: 1.8 hung daemon + double SIGTERM -> first sends Resize(120, 35), second aborts
        // the wait and exits 1 (unconfirmed).
        {
            let (mut s, mut dec) = handshake_18(&ln);
            let rz: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(rz.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));
            term2_rz_tx.send(()).unwrap();
            term2_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        // 2c: 1.9 SIGTERM after queued notice prints queued notice via leave().
        {
            let (mut s, _) = ln.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut dec = FrameDecoder::default();
            assert_eq!(read_mock_frame(&mut s, &mut dec).ty, ty::HELLO);
            let welcome_19 = Welcome {
                proto: [1, 9],
                daemon: "g3d-termd/test-1.9".into(),
                engine: "test".into(),
                ns: Some("test".into()),
                pid: Some(1),
                features: vec!["raw".into(), "transient_take".into(), "release".into(), "take_if_vacant".into()],
                max_frame: 1 << 20,
                instance: Some("inst-19-sig".into()),
                generation: Some(1),
                holder: None,
                conn: None,
            };
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome_19)).unwrap();
            let req: Request = serde_json::from_slice(&read_mock_frame(&mut s, &mut dec).payload).unwrap();
            assert!(matches!(req.op, Op::Subscribe(_)));
            let sr = SubscribeReply {
                handle: 7,
                cols: 48,
                rows: 28,
                seq: 5,
                role: Role::Own,
                transient: Some(true),
                generation: Some(1),
                lease: Some("tok-sig".into()),
                owner_seq: None,
                created_at: None,
            };
            s.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sr })).unwrap();
            s.write_all(&frame::encode_repaint(7, RepaintHead { seq: 5, cols: 48, rows: 28, flags: 0 }, b"READY"))
                .unwrap();
            s.write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &Event::Role { role: Role::Attach, reason: Some("upgrade".into()) },
            ))
            .unwrap();
            s.write_all(&frame::encode_output(7, 6, b"UPG_QUEUED")).unwrap();
            // Keep socket open until g3d exits on SIGTERM.
            let mut b = [0u8; 64];
            let _ = std::io::Read::read(&mut s, &mut b);
        }
    });

    // 2a-i: 1.8 SIGTERM (ok).
    let mut s1 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    s1.expect_poll(b"READY", 5);
    unsafe { libc::kill(s1.child.id() as i32, libc::SIGTERM) };
    let st1 = s1.wait_exit_event(5);
    let m1 = rustix::termios::tcgetattr(&s1.master).unwrap().local_modes;
    assert_eq!(st1.code(), Some(0), "1.8 SIGTERM (ok) must exit 0: {:?}", String::from_utf8_lossy(&s1.seen));
    assert!(m1.contains(LocalModes::ICANON | LocalModes::ECHO));

    // 2a-ii: 1.8 SIGTERM (refused).
    let mut s2 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    s2.expect_poll(b"READY", 5);
    unsafe { libc::kill(s2.child.id() as i32, libc::SIGTERM) };
    let st2 = s2.wait_exit_event(5);
    let m2 = rustix::termios::tcgetattr(&s2.master).unwrap().local_modes;
    let out2 = String::from_utf8_lossy(&s2.seen);
    assert_eq!(st2.code(), Some(1), "1.8 SIGTERM (refused) must exit 1: {out2:?}");
    assert!(m2.contains(LocalModes::ICANON | LocalModes::ECHO));
    assert!(out2.contains("could not restore 120x35"), "expected restore-failed message: {out2:?}");

    // 2b: 1.8 SIGHUP sends Resize(120, 35) first and exits 1 (unconfirmed) without waiting.
    let mut s3 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    s3.expect_poll(b"READY", 5);
    unsafe { libc::kill(s3.child.id() as i32, libc::SIGHUP) };
    let st3 = s3.wait_exit_event(5);
    let m3 = rustix::termios::tcgetattr(&s3.master).unwrap().local_modes;
    hup_rz_rx.recv_timeout(Duration::from_secs(5)).expect("1.8 SIGHUP must send fallback Resize(120, 35) before exit");
    hup_done_tx.send(()).unwrap();
    let out3 = String::from_utf8_lossy(&s3.seen);
    assert_eq!(st3.code(), Some(1), "1.8 SIGHUP unconfirmed must exit 1 without waiting for reply: {out3:?}");
    assert!(out3.contains("120x35") && out3.contains("not confirmed"), "expected unconfirmed note: {out3:?}");
    assert!(m3.contains(LocalModes::ICANON | LocalModes::ECHO));

    // 2b-ii: 1.8 hung daemon + second SIGTERM aborts wait and exits 1 (unconfirmed).
    let mut s3b = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    s3b.expect_poll(b"READY", 5);
    unsafe { libc::kill(s3b.child.id() as i32, libc::SIGTERM) };
    term2_rz_rx.recv_timeout(Duration::from_secs(5)).expect("1.8 first SIGTERM must send Resize(120, 35)");
    unsafe { libc::kill(s3b.child.id() as i32, libc::SIGTERM) };
    let st3b = s3b.wait_exit_event(5);
    let m3b = rustix::termios::tcgetattr(&s3b.master).unwrap().local_modes;
    term2_done_tx.send(()).unwrap();
    let out3b = String::from_utf8_lossy(&s3b.seen);
    assert_eq!(st3b.code(), Some(1), "1.8 second SIGTERM unconfirmed must exit 1: {out3b:?}");
    assert!(out3b.contains("120x35") && out3b.contains("not confirmed"), "expected unconfirmed note: {out3b:?}");
    assert!(m3b.contains(LocalModes::ICANON | LocalModes::ECHO));

    // 2c: SIGTERM prints queued notice via leave().
    let mut s4 = Outer::spawn_with(&sock, &["attach", "t", "--take", "--restore"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    s4.expect_poll(b"UPG_QUEUED", 5);
    unsafe { libc::kill(s4.child.id() as i32, libc::SIGTERM) };
    let st4 = s4.wait_exit_event(5);
    let m4 = rustix::termios::tcgetattr(&s4.master).unwrap().local_modes;
    let out4 = String::from_utf8_lossy(&s4.seen);
    assert_eq!(st4.code(), Some(0), "SIGTERM with queued notice must exit 0: {out4:?}");
    assert!(m4.contains(LocalModes::ICANON | LocalModes::ECHO));
    assert!(out4.contains("transient lease ended"), "SIGTERM must print queued notices via leave(): {out4:?}");
    assert!(out4.contains("[detached from t]"), "SIGTERM missing detach message: {out4:?}");

    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A blocked stdout (FIFO nobody reads, attached to a terminal flooding with `yes`) must never
/// prevent `g3d attach` from exiting:
/// - `SIGTERM` sends `release` (termd immediately restores the prior owner), and while the output
///   thread stays blocked inside stdout `write_all` (unable to read the reply), a second `SIGTERM`
///   aborts the wait and exits `0` immediately without waiting on stdout.
/// - `SIGHUP` exits `0` immediately without waiting on stdout, and the closed socket triggers
///   termd's immediate 1.9 EOF restore.
#[test]
fn attach_blocked_stdout_fifo_exits_on_double_sigterm_and_sighup() {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let d = Daemon::start();
    let mut wall = Client::connect(&d.socket, "wall-a").unwrap();
    wall.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _: CreateReply = wall
        .request(Op::Create(Create {
            id: "flood".into(),
            argv: Some(vec!["yes".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    let sub_wall: SubscribeReply = wall
        .request(Op::Subscribe(Subscribe {
            id: "flood".into(),
            mode: Mode::None,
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

    // Helper: wait for child stderr pipe to reach EOF using poll(2) (no sleeps, bounded timeout).
    let wait_stderr_exit = |child: &mut Child,
                            stderr: std::process::ChildStderr,
                            label: &str|
     -> (Option<i32>, String) {
        rustix::fs::fcntl_setfl(stderr.as_fd(), rustix::fs::OFlags::NONBLOCK).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: g3d hung on blocked stdout FIFO; stderr so far: {:?}", String::from_utf8_lossy(&out));
            }
            let mut pfd = libc::pollfd { fd: stderr.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll stderr: {}", std::io::Error::last_os_error());
            }
            if rc == 0 {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: g3d hung on blocked stdout FIFO; stderr so far: {:?}", String::from_utf8_lossy(&out));
            }
            match rustix::io::read(&stderr, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::AGAIN)
                    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 =>
                {
                    break;
                }
                Err(rustix::io::Errno::AGAIN) => {}
                Err(e) => panic!("read stderr: {e}"),
            }
        }
        let st = child.wait().unwrap();
        (st.code(), String::from_utf8_lossy(&out).into_owned())
    };

    // Opens a fresh named FIFO with its kernel buffer 100% pre-filled so the child's very first
    // blocking write(1, ...) stalls immediately (zero sleeps). Returns (reader_held_open, writer).
    let make_full_fifo = |name: &str| -> (OwnedFd, OwnedFd) {
        let path = d.dir.join(name);
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0, "mkfifo: {}", std::io::Error::last_os_error());
        let rd = rustix::fs::open(
            &path,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let wr = rustix::fs::open(
            &path,
            rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let fill = [b'x'; 4096];
        loop {
            match rustix::io::write(&wr, &fill) {
                Ok(0) | Err(rustix::io::Errno::AGAIN) => break,
                Ok(_) => {}
                Err(e) => panic!("prefill fifo: {e}"),
            }
        }
        // Switch write end back to blocking mode before handing it to `g3d` as stdout.
        rustix::fs::fcntl_setfl(wr.as_fd(), rustix::fs::OFlags::empty()).unwrap();
        (rd, wr)
    };

    // 1. SIGTERM, then second SIGTERM on a blocked FIFO stdout.
    {
        let (_fifo_rd, fifo_wr) = make_full_fifo("out-sigterm.fifo");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.arg("--socket")
            .arg(&d.socket)
            .args(["attach", "flood", "--take", "--restore"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(fifo_wr))
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let _stdin = child.stdin.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        // Wait until g3d has subscribed and taken the transient lease from wall-a.
        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });

        // First SIGTERM: g3d sends `release` to termd (which restores wall-a immediately!), while
        // g3d's output thread is blocked on the full FIFO and cannot read the reply.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });

        // Second SIGTERM: aborts the wait and exits 0 immediately without waiting on stdout.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let (code, err_text) = wait_stderr_exit(&mut child, stderr, "double-SIGTERM");
        assert_eq!(code, Some(0), "double SIGTERM on blocked 1.9 FIFO must exit 0; stderr: {err_text:?}");
        assert!(err_text.contains("[detached from flood]"), "expected detach notice; stderr: {err_text:?}");
    }

    // 2. SIGHUP on a blocked FIFO stdout: exits 0 immediately and 1.9 EOF restores wall-a.
    {
        let (_fifo_rd, fifo_wr) = make_full_fifo("out-sighup.fifo");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.arg("--socket")
            .arg(&d.socket)
            .args(["attach", "flood", "--take", "--restore"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(fifo_wr))
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let _stdin = child.stdin.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Attach, reason: None });
        unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
        let (code, err_text) = wait_stderr_exit(&mut child, stderr, "SIGHUP");
        assert_eq!(code, Some(0), "SIGHUP on blocked 1.9 FIFO must exit 0; stderr: {err_text:?}");
        assert!(err_text.contains("[detached from flood]"), "expected detach notice; stderr: {err_text:?}");
        wait_event(&mut wall, sub_wall.handle, |e| *e == Event::Role { role: Role::Own, reason: None });
    }
}

/// Attaching (without `--take`) from a tty smaller than the terminal warns on stderr without
/// sleeping and queues the same warning so `leave()` reprints it after leaving raw mode (the
/// initial `REPAINT` may cover the first copy).
#[test]
fn attach_small_tty_warns_without_sleeping_and_reprints_after_exit() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "creator").unwrap();
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "big".into(),
            argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
            cols: 120,
            rows: 35,
            ..Default::default()
        }))
        .unwrap();
    drop(c);

    let mut a = Outer::spawn_with(&d.socket, &["attach", "big"], 48, 28, |cmd, _| {
        scrub_attach_env(cmd);
    });
    a.expect_poll(b"READY", 5);
    a.type_(b"\x1c\x1c");
    assert_eq!(a.wait_exit_event(5).code(), Some(0));

    let out = String::from_utf8_lossy(&a.seen);
    let warn = "g3d: big is 120x35 and this window is 48x28: lines will wrap wrong.";
    let detach = "[detached from big]";
    let reset = "\x1b[H\x1b[2J";

    let first_warn = out.find(warn).unwrap_or_else(|| panic!("initial small-tty warning missing: {out:?}"));
    let ready_pos = out.find("READY").unwrap_or_else(|| panic!("READY missing: {out:?}"));
    assert!(first_warn < ready_pos, "initial warning must print before REPAINT: {out:?}");

    let last_reset = out.rfind(reset).unwrap_or_else(|| panic!("leave() RESET missing: {out:?}"));
    let after_reset = &out[last_reset + reset.len()..];
    let second_warn = after_reset.find(warn).unwrap_or_else(|| {
        panic!("leave() must reprint queued small-tty warning after cooked mode restore: {after_reset:?}")
    });
    let detach_pos = after_reset.find(detach).unwrap_or_else(|| panic!("detach notice missing: {after_reset:?}"));
    assert!(second_warn < detach_pos, "reprinted warning must precede detach notice: {after_reset:?}");
}

/// Spawns `g3d --fd <raw_fd> <args...>` on a real PTY, clearing `FD_CLOEXEC` on `raw_fd` in
/// `pre_exec` so the child inherits it at the same fd number.
fn spawn_outer_fd(fd: BorrowedFd<'_>, args: &[&str], cols: u16, rows: u16, setup: impl FnOnce(&mut Command)) -> Outer {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    assert!(raw >= 3, "inherited --fd must be >= 3, got {raw}");
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap();
    let slave = rustix::fs::open(
        name.as_c_str(),
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    rustix::termios::tcsetwinsize(
        &master,
        rustix::termios::Winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 },
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    cmd.args(["--fd", &raw.to_string()]).args(args);
    setup(&mut cmd);
    cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    unsafe {
        cmd.pre_exec(move || {
            rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(raw), rustix::io::FdFlags::empty())?;
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    rustix::fs::fcntl_setfl(master.as_fd(), rustix::fs::OFlags::NONBLOCK).unwrap();
    Outer { master, child, seen: Vec::new() }
}

/// Runs `g3d --fd <raw_fd> <args...>` non-interactively (null stdin, piped stdout/stderr) after
/// clearing `FD_CLOEXEC` on `raw_fd` in `pre_exec`.
fn run_g3d_fd(fd: BorrowedFd<'_>, args: &[&str], setup: impl FnOnce(&mut Command)) -> std::process::Output {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    assert!(raw >= 3, "inherited --fd must be >= 3, got {raw}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    cmd.args(["--fd", &raw.to_string()]).args(args).stdin(Stdio::null());
    setup(&mut cmd);
    unsafe {
        cmd.pre_exec(move || {
            rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(raw), rustix::io::FdFlags::empty())?;
            Ok(())
        });
    }
    cmd.output().unwrap()
}

/// Reads a single `\n`-terminated line byte-by-byte without buffering past `\n`.
fn read_line_unbuffered(r: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match r.read(&mut b)? {
            0 => break,
            _ => {
                out.push(b[0]);
                if b[0] == b'\n' {
                    break;
                }
            }
        }
    }
    Ok(String::from_utf8(out).expect("UTF-8 line"))
}

struct StreamProxy {
    client_side: std::os::unix::net::UnixStream,
    daemon_side: std::os::unix::net::UnixStream,
    join: Option<std::thread::JoinHandle<()>>,
}

impl StreamProxy {
    /// Mimics a stream wrapper (`{"op":"dial",...}\n` -> `{"ok":true}\n`, then raw bidirectional
    /// bytes to `daemon_sock`). The caller consumes the `{"ok":true}\n` preamble before handing
    /// the returned `UnixStream` to `g3d --fd`.
    fn dial(daemon_sock: &std::path::Path) -> (std::os::unix::net::UnixStream, Self) {
        use std::io::Write;
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        let (mut caller, mut proxy_client) = UnixStream::pair().unwrap();
        let daemon = UnixStream::connect(daemon_sock).unwrap();
        let proxy_client_ctl = proxy_client.try_clone().unwrap();
        let daemon_ctl = daemon.try_clone().unwrap();

        let join = std::thread::spawn(move || {
            let line = read_line_unbuffered(&mut proxy_client).unwrap();
            assert_eq!(line, "{\"op\":\"dial\",\"service\":\"termd/test\"}\n");
            proxy_client.write_all(b"{\"ok\":true}\n").unwrap();

            let mut c_r = proxy_client.try_clone().unwrap();
            let mut d_w = daemon.try_clone().unwrap();
            let c2d = std::thread::spawn(move || {
                let _ = std::io::copy(&mut c_r, &mut d_w);
                let _ = d_w.shutdown(Shutdown::Write);
            });
            let mut d_r = daemon;
            let mut c_w = proxy_client;
            let _ = std::io::copy(&mut d_r, &mut c_w);
            let _ = c_w.shutdown(Shutdown::Write);
            let _ = c2d.join();
        });

        caller.write_all(b"{\"op\":\"dial\",\"service\":\"termd/test\"}\n").unwrap();
        let resp = read_line_unbuffered(&mut caller).unwrap();
        assert_eq!(resp, "{\"ok\":true}\n");
        (caller, StreamProxy { client_side: proxy_client_ctl, daemon_side: daemon_ctl, join: Some(join) })
    }

    /// Abruptly shuts down both ends of the proxied stream so the client sees immediate EOF. The
    /// sockets stay open, as a half-closing proxy's do: a client blocked in `recv` can miss that
    /// on macOS (`client::wait_readable`).
    fn cut(&self) {
        use std::net::Shutdown;
        let _ = self.client_side.shutdown(Shutdown::Both);
        let _ = self.daemon_side.shutdown(Shutdown::Both);
    }
}

impl Drop for StreamProxy {
    fn drop(&mut self) {
        self.cut();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// CLI validation and invalid-fd handling for `g3d --fd <N>`.
#[test]
fn fd_flag_cli_and_invalid_fd_errors() {
    use std::os::unix::net::{UnixDatagram, UnixStream};

    // 1. CLI usage errors -> exit 2.
    for args in
        [&["--fd", "2", "ls"][..], &["--fd", "5", "--ns", "foo", "ls"], &["--fd", "5", "--socket", "/tmp/x", "ls"]]
    {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        let out = cmd.args(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "args {args:?} must exit 2: {}", String::from_utf8_lossy(&out.stderr));
    }

    // 2. `g3d --fd <N> upgrade` -> exit 2 (cannot reconnect or signal holder over --fd).
    let (a, _b) = UnixStream::pair().unwrap();
    let out = run_g3d_fd(a.as_fd(), &["upgrade"], |_| {});
    assert_eq!(out.status.code(), Some(2), "upgrade over --fd must exit 2: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("upgrade cannot run over --fd"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Closed fd -> exit 1 (NOT 75).
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd);
    let out = cmd.args(["--fd", "99", "ls"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "closed fd must exit 1: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a connected stream socket"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 4. Pipe (non-socket fd) -> exit 1 (NOT 75).
    let (pipe_rd, _pipe_wr) = rustix::pipe::pipe().unwrap();
    let out = run_g3d_fd(pipe_rd.as_fd(), &["ls"], |_| {});
    assert_eq!(out.status.code(), Some(1), "pipe fd must exit 1: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a connected stream socket"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 5. SOCK_DGRAM socket -> exit 1 (NOT 75).
    let (dgram, _dgram_peer) = UnixDatagram::pair().unwrap();
    let out = run_g3d_fd(dgram.as_fd(), &["ls"], |_| {});
    assert_eq!(out.status.code(), Some(1), "dgram fd must exit 1: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a stream socket"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 6. Listening SOCK_STREAM socket -> exit 1 (NOT 75) on non-Apple platforms.
    #[cfg(not(target_vendor = "apple"))]
    {
        use std::os::unix::net::UnixListener;
        let dir = mkdtemp("g3d-fd-listen");
        let sock = dir.join("l.sock");
        let ln = UnixListener::bind(&sock).unwrap();
        let out = run_g3d_fd(ln.as_fd(), &["ls"], |_| {});
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.status.code(), Some(1), "listening fd must exit 1: {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("listening socket"),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `g3d --fd <N>` starts at `HELLO` after a caller consumes its transport preamble, ignores
/// `$G3D_TERMD_SOCKET`, and works for `new`, `ls`, `attach`, and `attach --take --restore`.
#[test]
fn fd_flag_after_transport_preamble_ls_new_attach_and_ignores_env() {
    let d = Daemon::start();

    // 1. `g3d --fd <N> new` creates a terminal over the proxied stream while $G3D_TERMD_SOCKET
    //    points at a nonexistent path (must be ignored).
    {
        let (fd, _proxy) = StreamProxy::dial(&d.socket);
        let out = run_g3d_fd(
            fd.as_fd(),
            &["new", "fd-term", "--cols", "80", "--rows", "24", "--", "sh", "-c", "printf READY; exec cat"],
            |cmd| {
                cmd.env("G3D_TERMD_SOCKET", "/nonexistent/must-be-ignored.sock");
            },
        );
        drop(fd);
        assert!(out.status.success(), "new over --fd failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("fd-term"),
            "stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // 2. `g3d --fd <N> ls` lists it over a freshly dialed proxied stream.
    {
        let (fd, _proxy) = StreamProxy::dial(&d.socket);
        let out = run_g3d_fd(fd.as_fd(), &["ls"], |cmd| {
            cmd.env("G3D_TERMD_SOCKET", "/nonexistent/must-be-ignored.sock");
        });
        drop(fd);
        assert!(out.status.success(), "ls over --fd failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("fd-term"),
            "stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // 3. `g3d --fd <N> attach fd-term` through a real PTY: repaint, typing, clean detach (exit 0).
    {
        let (fd, _proxy) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd.as_fd(), &["attach", "fd-term"], 80, 24, |cmd| {
            cmd.env("G3D_TERMD_SOCKET", "/nonexistent/must-be-ignored.sock");
        });
        drop(fd);
        o.expect_poll(b"READY", 5);
        o.type_(b"hello-over-fd\r");
        o.expect_poll(b"hello-over-fd", 5);
        o.type_(b"\x1c\x1c");
        assert_eq!(o.wait_exit_event(5).code(), Some(0));
        assert!(
            String::from_utf8_lossy(&o.seen).contains("[detached from fd-term]"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
    }

    // 4. `g3d --fd <N> attach fd-term --take --restore`: resizes to 100x30 and restores 80x24 on detach.
    {
        let (fd, _proxy) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd.as_fd(), &["attach", "fd-term", "--take", "--restore"], 100, 30, |_| {});
        drop(fd);
        o.expect_poll(b"READY", 5);
        let l = list(&d.socket);
        assert_eq!((l[0].cols, l[0].rows), (100, 30));
        o.type_(b"\x1c\x1c");
        assert_eq!(o.wait_exit_event(5).code(), Some(0));
        let l = list(&d.socket);
        assert_eq!((l[0].cols, l[0].rows), (80, 24), "clean detach over --fd must restore size");
    }
}

/// `g3d --fd <N>` exit codes: 75 (`EX_TEMPFAIL`) on `ERROR restart` or abrupt stream EOF after
/// reaching Live (`attach`, `watch`, `status --follow`), 76 (`EX_PROTOCOL`) before Live (e.g.
/// during `HELLO`), 0 on `Event::Closed` and `ERROR exiting`, and 1 on `ERROR brain_failed` —
/// always restoring cooked mode on PTY exit.
#[test]
fn fd_flag_exit_codes_restart_eof_closed_and_exiting() {
    use g3d_wire::frame::{self, ty};
    use rustix::termios::LocalModes;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    let d = Daemon::start();
    let mut ctrl = Client::connect(&d.socket, "ctrl").unwrap();
    for id in ["a", "b"] {
        let _: CreateReply = ctrl
            .request(Op::Create(Create {
                id: id.into(),
                argv: Some(vec!["sh".into(), "-c".into(), "printf READY; exec cat".into()]),
                cols: 80,
                rows: 24,
                ..Default::default()
            }))
            .unwrap();
    }

    // 1. Abrupt stream EOF mid-session on `g3d --fd <N> attach a` -> exit 75 + cooked mode restored.
    {
        let (fd, proxy) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd.as_fd(), &["attach", "a"], 80, 24, |_| {});
        drop(fd);
        o.expect_poll(b"READY", 5);
        proxy.cut();
        assert_eq!(
            o.wait_exit_event(5).code(),
            Some(75),
            "abrupt EOF on --fd attach must exit 75; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        let modes = rustix::termios::tcgetattr(&o.master).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO), "tty not restored on exit 75: {modes:?}");
        assert!(
            String::from_utf8_lossy(&o.seen).contains("connection lost; the caller may reconnect"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        assert!(
            !String::from_utf8_lossy(&o.seen).contains("cannot reconnect over --fd"),
            "old wording must be gone; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
    }

    // 1b. Abrupt stream EOF mid-session on `g3d --fd <N> watch a` -> exit 75 + cooked mode restored.
    {
        let (fd, proxy) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd.as_fd(), &["watch", "a"], 80, 24, |_| {});
        drop(fd);
        o.expect_poll(b"READY", 5);
        proxy.cut();
        assert_eq!(
            o.wait_exit_event(5).code(),
            Some(g3d::EXIT_RECONNECT),
            "abrupt EOF on --fd watch must exit 75; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        let modes = rustix::termios::tcgetattr(&o.master).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO), "tty not restored on exit 75: {modes:?}");
        assert!(
            String::from_utf8_lossy(&o.seen).contains("connection lost; the caller may reconnect"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        assert!(
            !String::from_utf8_lossy(&o.seen).contains("cannot reconnect over --fd"),
            "old wording must be gone; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
    }

    // 2. Abrupt stream EOF mid-session on `g3d --fd <N> status --follow --json` -> exit 75.
    {
        let (fd, proxy) = StreamProxy::dial(&d.socket);
        let raw = fd.as_raw_fd();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.args(["--fd", &raw.to_string(), "status", "--follow", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(raw), rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        drop(fd);
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("\"daemon\""), "first status JSON missing: {line:?}");
        proxy.cut();
        assert_eq!(child.wait().unwrap().code(), Some(75), "abrupt EOF on --fd status --follow must exit 75");
    }

    // 3. `Event::Closed` (`Op::Kill`) on `g3d --fd <N> attach b` -> exit 0.
    {
        let (fd, _proxy) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd.as_fd(), &["attach", "b"], 80, 24, |_| {});
        drop(fd);
        o.expect_poll(b"READY", 5);
        let _: Empty = ctrl.request(Op::Kill(Kill { id: "b".into(), signal: None })).unwrap();
        assert_eq!(
            o.wait_exit_event(5).code(),
            Some(0),
            "Event::Closed on --fd attach must exit 0; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        assert!(
            String::from_utf8_lossy(&o.seen).contains("[b exited]"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
    }

    // 4. Real brain `Op::Upgrade` (`ERROR restart`) on both `attach a` and `status --follow --json` -> exit 75.
    {
        let (fd_att, _proxy_att) = StreamProxy::dial(&d.socket);
        let mut o = spawn_outer_fd(fd_att.as_fd(), &["attach", "a"], 80, 24, |_| {});
        drop(fd_att);
        o.expect_poll(b"READY", 5);

        let (fd_st, _proxy_st) = StreamProxy::dial(&d.socket);
        let raw_st = fd_st.as_raw_fd();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.args(["--fd", &raw_st.to_string(), "status", "--follow", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(raw_st), rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        let mut st_child = cmd.spawn().unwrap();
        drop(fd_st);
        let mut reader = BufReader::new(st_child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("\"daemon\""), "first status JSON missing: {line:?}");

        let _: UpgradeReply = ctrl.request(Op::Upgrade(Upgrade { binary: None, holder: None })).unwrap();

        assert_eq!(
            o.wait_exit_event(10).code(),
            Some(75),
            "ERROR restart on --fd attach must exit 75; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        let modes = rustix::termios::tcgetattr(&o.master).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO), "tty not restored on restart: {modes:?}");
        assert!(
            String::from_utf8_lossy(&o.seen).contains("connection lost; the caller may reconnect"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        assert!(
            !String::from_utf8_lossy(&o.seen).contains("cannot reconnect over --fd"),
            "old wording must be gone; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        assert_eq!(st_child.wait().unwrap().code(), Some(75), "ERROR restart on --fd status --follow must exit 75");
    }

    // 5. Wire-level mock peer checks over `UnixStream::pair()`:
    //    (a) `ERROR exiting` on `attach` -> exit 0 + cooked mode restored.
    {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let read_one = |s: &mut UnixStream, dec: &mut FrameDecoder, buf: &mut [u8]| -> Frame {
                loop {
                    if let Some(f) = dec.next_frame().unwrap() {
                        return f;
                    }
                    let n = s.read(buf).unwrap();
                    assert!(n > 0, "unexpected EOF from g3d");
                    dec.feed(&buf[..n]);
                }
            };
            let hello = read_one(&mut srv, &mut dec, &mut buf);
            assert_eq!(hello.ty, ty::HELLO);
            let w = Welcome {
                proto: PROTO,
                daemon: "mock".into(),
                engine: "mock".into(),
                ns: None,
                pid: Some(1),
                features: vec!["status".into()],
                max_frame: 16 * 1024 * 1024,
                instance: Some("inst-1".into()),
                generation: Some(1),
                holder: None,
                conn: Some(1),
            };
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sub_f = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sub_f.payload).unwrap();
            let sub_body = SubscribeReply {
                handle: 1,
                seq: 0,
                cols: 80,
                rows: 24,
                role: Role::Attach,
                owner_seq: Some(1),
                transient: None,
                lease: None,
                generation: Some(1),
                created_at: Some(1),
            };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_body }))
                .unwrap();
            let head = RepaintHead { seq: 0, cols: 80, rows: 24, flags: 0 };
            srv.write_all(&frame::encode_repaint(1, head, b"READY-MOCK")).unwrap();
            go_rx.recv().unwrap();
            let err = WireError::new(code::EXITING, "namespace leaving: stop");
            srv.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        });
        let mut o = spawn_outer_fd(client_fd.as_fd(), &["attach", "mock"], 80, 24, |_| {});
        drop(client_fd);
        o.expect_poll(b"READY-MOCK", 5);
        go_tx.send(()).unwrap();
        assert_eq!(
            o.wait_exit_event(5).code(),
            Some(0),
            "ERROR exiting on --fd attach must exit 0; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        let modes = rustix::termios::tcgetattr(&o.master).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO), "tty not restored on exiting: {modes:?}");
        t.join().unwrap();
    }

    //    (b) `ERROR exiting` on `status --follow --json` -> exit 0.
    {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            let read_one = |s: &mut UnixStream, dec: &mut FrameDecoder, buf: &mut [u8]| -> Frame {
                loop {
                    if let Some(f) = dec.next_frame().unwrap() {
                        return f;
                    }
                    let n = s.read(buf).unwrap();
                    assert!(n > 0);
                    dec.feed(&buf[..n]);
                }
            };
            let _ = read_one(&mut srv, &mut dec, &mut buf);
            let w = Welcome {
                proto: PROTO,
                daemon: "mock".into(),
                engine: "mock".into(),
                ns: None,
                pid: Some(1),
                features: vec!["status".into()],
                max_frame: 16 * 1024 * 1024,
                instance: Some("inst-1".into()),
                generation: Some(1),
                holder: None,
                conn: Some(1),
            };
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sf = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sf.payload).unwrap();
            let sf_body = StatusFollowReply { interval_ms: 250 };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sf_body }))
                .unwrap();
            let err = WireError::new(code::EXITING, "namespace leaving: stop");
            srv.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["status", "--follow", "--json"], |_| {});
        drop(client_fd);
        assert_eq!(out.status.code(), Some(0), "ERROR exiting on --fd status --follow must exit 0");
        t.join().unwrap();
    }

    //    (c) `ERROR brain_failed` on `HELLO` -> exit 1 (NOT 75!).
    for args in [&["ls"][..], &["attach", "mock"]] {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let err = WireError::new(code::BRAIN_FAILED, "brain failed");
            let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
        });
        let out = run_g3d_fd(client_fd.as_fd(), args, |_| {});
        drop(client_fd);
        assert_eq!(
            out.status.code(),
            Some(1),
            "brain_failed on --fd {args:?} must exit 1 (not 75); stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        t.join().unwrap();
    }

    //    (d) Abrupt EOF during `HELLO` (before Live) -> exit 76 (`EXIT_RECONNECT_PRE_LIVE`).
    for (args, quiet) in [
        (&["ls"][..], false),
        (&["attach", "mock"][..], false),
        (&["watch", "mock"][..], false),
        (&["status", "--follow", "--json"][..], true),
    ] {
        let (client_fd, srv) = UnixStream::pair().unwrap();
        drop(srv);
        let out = run_g3d_fd(client_fd.as_fd(), args, |_| {});
        drop(client_fd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(g3d::EXIT_RECONNECT_PRE_LIVE),
            "EOF during HELLO on --fd {args:?} must exit 76; stderr: {stderr}"
        );
        if !quiet {
            assert!(
                stderr.contains("connection lost; the caller may reconnect"),
                "missing reworded message on --fd {args:?}: {stderr:?}"
            );
            assert!(
                !stderr.contains("cannot reconnect over --fd"),
                "old wording must be gone on --fd {args:?}: {stderr:?}"
            );
        }
    }
}

/// Deterministic wire-level verification of the exact Live boundary (`75` vs `76`) across `attach`,
/// `watch`, `attach --take --restore` (1.8 fallback `list`), and `status --follow`, plus
/// `g3d capabilities [--json]`.
#[test]
fn fd_flag_live_vs_pre_live_exit_codes_and_capabilities() {
    use g3d_wire::frame::{self, ty};
    use rustix::termios::LocalModes;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let read_one = |s: &mut UnixStream, dec: &mut FrameDecoder, buf: &mut [u8]| -> Frame {
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return f;
            }
            let n = s.read(buf).unwrap();
            assert!(n > 0, "unexpected EOF from g3d");
            dec.feed(&buf[..n]);
        }
    };
    let make_welcome = |features: Vec<&str>| Welcome {
        proto: PROTO,
        daemon: "mock".into(),
        engine: "mock".into(),
        ns: None,
        pid: Some(1),
        features: features.into_iter().map(str::to_owned).collect(),
        max_frame: 16 * 1024 * 1024,
        instance: Some("inst-1".into()),
        generation: Some(1),
        holder: None,
        conn: Some(1),
    };

    // 1. Live starts strictly at `WELCOME` + `subscribe` ok (even before any `REPAINT`):
    //    immediate `ERROR restart` right after `subscribe` REPLY ok exits 75 and restores tty.
    {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec!["status"]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sub_f = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sub_f.payload).unwrap();
            let sub_body = SubscribeReply {
                handle: 1,
                seq: 0,
                cols: 80,
                rows: 24,
                role: Role::Attach,
                owner_seq: Some(1),
                transient: None,
                lease: None,
                generation: Some(1),
                created_at: Some(1),
            };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sub_body }))
                .unwrap();
            // Send ERROR restart immediately without sending REPAINT.
            let err = WireError::new(code::RESTART, "engine upgrading");
            srv.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        });
        let mut o = spawn_outer_fd(client_fd.as_fd(), &["attach", "mock"], 80, 24, |_| {});
        drop(client_fd);
        assert_eq!(
            o.wait_exit_event(5).code(),
            Some(g3d::EXIT_RECONNECT),
            "ERROR restart immediately after subscribe ok must exit 75; seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        let modes = rustix::termios::tcgetattr(&o.master).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO), "tty not restored on exit 75: {modes:?}");
        assert!(
            String::from_utf8_lossy(&o.seen).contains("connection lost; the caller may reconnect"),
            "seen: {:?}",
            String::from_utf8_lossy(&o.seen)
        );
        t.join().unwrap();
    }

    // 2. `status --follow --json`: Live starts at `WELCOME` + `status_follow` ok (even before the
    //    first `Event::Status` frame) -> `ERROR restart` exits 75.
    {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec!["status"]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sf = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sf.payload).unwrap();
            let sf_body = StatusFollowReply { interval_ms: 250 };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &ReplyOk { req: req.req, ok: true, body: &sf_body }))
                .unwrap();
            let err = WireError::new(code::RESTART, "engine upgrading");
            srv.write_all(&frame::encode_json(ty::ERROR, 0, &err)).unwrap();
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["status", "--follow", "--json"], |_| {});
        drop(client_fd);
        assert_eq!(
            out.status.code(),
            Some(g3d::EXIT_RECONNECT),
            "ERROR restart immediately after status_follow ok must exit 75; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        t.join().unwrap();
    }

    // 3. `ERROR restart` during `HELLO` -> exit 76 across `attach`, `watch`, `status --follow`.
    for (args, quiet) in [
        (&["attach", "mock"][..], false),
        (&["watch", "mock"][..], false),
        (&["status", "--follow", "--json"][..], true),
    ] {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let err = WireError::new(code::RESTART, "engine upgrading");
            let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
        });
        let out = run_g3d_fd(client_fd.as_fd(), args, |_| {});
        drop(client_fd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(g3d::EXIT_RECONNECT_PRE_LIVE),
            "ERROR restart during HELLO on {args:?} must exit 76; stderr: {stderr}"
        );
        if !quiet {
            assert!(stderr.contains("connection lost; the caller may reconnect"), "stderr: {stderr:?}");
            assert!(!stderr.contains("cannot reconnect over --fd"), "stderr: {stderr:?}");
        }
        t.join().unwrap();
    }

    // 4. After `WELCOME`, EOF or `ERROR restart` during `subscribe` (`attach` and `watch`) -> exit 76.
    for args in [&["attach", "mock"][..], &["watch", "mock"][..]] {
        for send_restart in [false, true] {
            let (client_fd, mut srv) = UnixStream::pair().unwrap();
            let w = make_welcome(vec!["status"]);
            let t = std::thread::spawn(move || {
                let mut dec = FrameDecoder::default();
                let mut buf = [0u8; 4096];
                assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
                srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
                let _sub = read_one(&mut srv, &mut dec, &mut buf);
                if send_restart {
                    let err = WireError::new(code::RESTART, "engine upgrading");
                    let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
                }
                // Otherwise drop srv for abrupt EOF.
            });
            let out = run_g3d_fd(client_fd.as_fd(), args, |_| {});
            drop(client_fd);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(g3d::EXIT_RECONNECT_PRE_LIVE),
                "pre-Live subscribe failure (restart={send_restart}) on {args:?} must exit 76; stderr: {stderr}"
            );
            assert!(stderr.contains("connection lost; the caller may reconnect"), "stderr: {stderr:?}");
            t.join().unwrap();
        }
    }

    // 5. After `WELCOME` (simulated 1.8 daemon without `transient_take`), EOF or `ERROR restart`
    //    on pre-subscribe `Op::List` (`attach --take --restore`) -> exit 76.
    for send_restart in [false, true] {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec![]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let list_f = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&list_f.payload).unwrap();
            assert!(matches!(req.op, Op::List), "expected pre-subscribe Op::List, got {:?}", req.op);
            if send_restart {
                let err = WireError::new(code::RESTART, "engine upgrading");
                let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
            }
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["attach", "mock", "--take", "--restore"], |_| {});
        drop(client_fd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(g3d::EXIT_RECONNECT_PRE_LIVE),
            "1.8 pre-subscribe Op::List failure (restart={send_restart}) must exit 76; stderr: {stderr}"
        );
        assert!(stderr.contains("connection lost; the caller may reconnect"), "stderr: {stderr:?}");
        t.join().unwrap();
    }

    // 6. After `WELCOME`, EOF or `ERROR restart` on `Op::StatusFollow` -> exit 76.
    for send_restart in [false, true] {
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec!["status"]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let _sf = read_one(&mut srv, &mut dec, &mut buf);
            if send_restart {
                let err = WireError::new(code::RESTART, "engine upgrading");
                let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
            }
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["status", "--follow", "--json"], |_| {});
        drop(client_fd);
        assert_eq!(
            out.status.code(),
            Some(g3d::EXIT_RECONNECT_PRE_LIVE),
            "pre-Live status_follow failure (restart={send_restart}) must exit 76; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        t.join().unwrap();
    }

    // 7. Non-reconnectable pre-Live errors keep their existing codes:
    //    `owned` -> 4, `no_terminal` -> 1, `exiting` on HELLO or subscribe -> 0.
    {
        // (a) `owned` on `attach --take --if-vacant` -> 4.
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec!["take_if_vacant"]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sub_f = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sub_f.payload).unwrap();
            let reply = ReplyErr { req: req.req, ok: false, error: WireError::new(code::OWNED, "already owned") };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &reply)).unwrap();
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["attach", "mock", "--take", "--if-vacant"], |_| {});
        drop(client_fd);
        assert_eq!(out.status.code(), Some(4), "owned must still exit 4: {}", String::from_utf8_lossy(&out.stderr));
        t.join().unwrap();
    }
    {
        // (b) `no_terminal` on `subscribe` -> 1.
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec![]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
            let sub_f = read_one(&mut srv, &mut dec, &mut buf);
            let req: Request = serde_json::from_slice(&sub_f.payload).unwrap();
            let reply = ReplyErr { req: req.req, ok: false, error: WireError::new(code::NO_TERMINAL, "missing") };
            srv.write_all(&frame::encode_json(ty::REPLY, 0, &reply)).unwrap();
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["attach", "mock"], |_| {});
        drop(client_fd);
        assert_eq!(
            out.status.code(),
            Some(1),
            "no_terminal must still exit 1: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        t.join().unwrap();
    }
    for on_subscribe in [false, true] {
        // (c) `ERROR exiting` during `HELLO` or `subscribe` -> 0.
        let (client_fd, mut srv) = UnixStream::pair().unwrap();
        let w = make_welcome(vec![]);
        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 4096];
            assert_eq!(read_one(&mut srv, &mut dec, &mut buf).ty, ty::HELLO);
            if on_subscribe {
                srv.write_all(&frame::encode_json(ty::WELCOME, 0, &w)).unwrap();
                let _sub = read_one(&mut srv, &mut dec, &mut buf);
            }
            let err = WireError::new(code::EXITING, "namespace leaving: stop");
            let _ = srv.write_all(&frame::encode_json(ty::ERROR, 0, &err));
        });
        let out = run_g3d_fd(client_fd.as_fd(), &["attach", "mock"], |_| {});
        drop(client_fd);
        assert_eq!(
            out.status.code(),
            Some(0),
            "ERROR exiting (on_subscribe={on_subscribe}) must exit 0: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        t.join().unwrap();
    }

    // 8. `g3d capabilities`, `g3d capabilities --json`, and `g3d --version` work without any daemon or socket.
    {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd);
        cmd.env("G3D_TERMD_SOCKET", "/nonexistent/caps-ignored.sock");
        let out = cmd.args(["capabilities", "--json"]).stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "capabilities --json failed: {}", String::from_utf8_lossy(&out.stderr));
        let caps: g3d::ClientCapabilities = serde_json::from_slice(&out.stdout).expect("valid capabilities JSON");
        assert_eq!(caps, g3d::ClientCapabilities::current());
        assert_eq!(caps.proto, g3d_wire::PROTO);
        assert_eq!(caps.build_revision, g3d::BUILD_REVISION);
        assert_eq!(caps.local_changes, g3d::LOCAL_CHANGES);
        let raw_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        if caps.build_revision.is_empty() {
            assert!(!caps.local_changes, "no-VCS build must not report local_changes");
            assert!(
                raw_json.get("build_revision").is_none(),
                "empty build_revision must be omitted from JSON: {raw_json}"
            );
        } else {
            assert_eq!(caps.build_revision.len(), 40, "expected 40-hex git SHA: {:?}", caps.build_revision);
            assert!(caps.build_revision.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(raw_json["build_revision"].as_str(), Some(g3d::BUILD_REVISION));
        }
        assert_eq!(raw_json["local_changes"].as_bool(), Some(g3d::LOCAL_CHANGES));
        assert!(caps.has(g3d::CAP_FD));
        assert!(caps.has(g3d::CAP_FD_LIVE_EXIT));
        assert!(caps.has(g3d::CAP_IF_VACANT));
        assert!(caps.has(g3d::CAP_RENAME));
        assert!(caps.has(g3d::CAP_RESTORE));

        let mut cmd_plain = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd_plain);
        cmd_plain.env("G3D_TERMD_SOCKET", "/nonexistent/caps-ignored.sock");
        let out_plain = cmd_plain.args(["capabilities"]).stdin(Stdio::null()).output().unwrap();
        assert!(out_plain.status.success(), "capabilities failed: {}", String::from_utf8_lossy(&out_plain.stderr));
        let lines: Vec<&str> = std::str::from_utf8(&out_plain.stdout).unwrap().lines().collect();
        assert_eq!(lines, g3d::CLIENT_CAPABILITIES);

        let mut cmd_ver = Command::new(env!("CARGO_BIN_EXE_g3d"));
        scrub_attach_env(&mut cmd_ver);
        cmd_ver.env("G3D_TERMD_SOCKET", "/nonexistent/caps-ignored.sock");
        let out_ver = cmd_ver.args(["--version"]).stdin(Stdio::null()).output().unwrap();
        assert!(out_ver.status.success(), "g3d --version failed: {}", String::from_utf8_lossy(&out_ver.stderr));
        assert_eq!(String::from_utf8_lossy(&out_ver.stdout).trim(), format!("g3d {}", g3d::DISPLAY_VERSION));
    }
}

#[test]
fn upgrade_all_upgrades_every_running_daemon_in_socket_dir_and_handles_empty_dir() {
    use std::os::unix::fs::DirBuilderExt as _;

    // 1. Empty socket directory exits 0 without touching any daemon.
    let empty_dir =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("upgrade-all-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&empty_dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&empty_dir).unwrap();
    let mut cmd_empty = Command::new(env!("CARGO_BIN_EXE_g3d"));
    scrub_attach_env(&mut cmd_empty);
    cmd_empty.env("G3D_TERMD_DIR", &empty_dir);
    let out = cmd_empty.args(["upgrade", "--all"]).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "empty dir failed: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no running daemons"),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = std::fs::remove_dir_all(&empty_dir);

    // 2. Two live daemons + a stale un-listening socket in one G3D_TERMD_DIR: `g3d upgrade --all`
    //    upgrades both live daemons and skips the stale socket (zero sleeps, zero unsafe).
    struct ManagedDaemon {
        socket: PathBuf,
    }
    impl Drop for ManagedDaemon {
        fn drop(&mut self) {
            if let Ok(mut c) = g3d::client::Client::connect(&self.socket, "cleanup") {
                let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = c.request::<Empty>(Op::Stop);
                // Wait for the daemon to close the socket cleanly (no polling sleep).
                while c.next_frame().is_ok() {}
            }
        }
    }

    let g3d_bin = PathBuf::from(env!("CARGO_BIN_EXE_g3d"));
    let termd_bin = g3d_bin.with_file_name("g3d-termd");
    assert!(termd_bin.is_file(), "no {} — build g3d-termd first", termd_bin.display());

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("upgrade-all-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();

    let start_in = |ns: &str| {
        let socket = dir.join(format!("termd-{ns}.sock"));
        let target = g3d::start::Target::Socket(socket.clone());
        let extra = [
            std::ffi::OsString::from("--idle-exit"),
            std::ffi::OsString::from("60"),
            std::ffi::OsString::from("--config"),
            dir.join(format!("{ns}.toml")).into_os_string(),
        ];
        g3d::start::start_daemon_only_with(&target, Some(&termd_bin), &extra, Some(&dir), Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("start daemon {ns}: {e}"));
        ManagedDaemon { socket }
    };

    let d1 = start_in("alpha");
    let d2 = start_in("beta");
    // A stale un-listening socket in the same dir must be skipped without aborting live upgrades.
    {
        let _stale = std::os::unix::net::UnixListener::bind(dir.join("termd-stale.sock")).unwrap();
    }
    let g1_before = g3d::client::Client::connect(&d1.socket, "test").unwrap().welcome.generation.unwrap_or(0);
    let g2_before = g3d::client::Client::connect(&d2.socket, "test").unwrap().welcome.generation.unwrap_or(0);

    let mut cmd = Command::new(&g3d_bin);
    scrub_attach_env(&mut cmd);
    cmd.env("G3D_TERMD_DIR", &dir);
    let out = cmd.args(["upgrade", "--all", "--binary"]).arg(&termd_bin).stdin(Stdio::null()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "g3d upgrade --all failed:\nstdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("termd-alpha.sock:"), "missing alpha line:\n{stdout}");
    assert!(stdout.contains("termd-beta.sock:"), "missing beta line:\n{stdout}");
    assert!(stdout.contains("termd-stale.sock: skipped (not listening)"), "missing stale skip line:\n{stdout}");

    let g1_after = g3d::client::Client::connect(&d1.socket, "test").unwrap().welcome.generation.unwrap_or(0);
    let g2_after = g3d::client::Client::connect(&d2.socket, "test").unwrap().welcome.generation.unwrap_or(0);
    assert!(g1_after > g1_before, "alpha gen did not advance ({g1_before} -> {g1_after})");
    assert!(g2_after > g2_before, "beta gen did not advance ({g2_before} -> {g2_after})");

    // 3. Regression (D2): an accepting-but-silent listener sorted BEFORE live daemons must time
    //    out boundedly, record a failure (non-zero exit), and still upgrade the remaining live
    //    daemons instead of hanging the sweep.
    let _mute = std::os::unix::net::UnixListener::bind(dir.join("termd-0mute.sock")).unwrap();
    let mut cmd_mute = Command::new(&g3d_bin);
    scrub_attach_env(&mut cmd_mute);
    cmd_mute.env("G3D_TERMD_DIR", &dir);
    let out_mute =
        cmd_mute.args(["upgrade", "--all", "--binary"]).arg(&termd_bin).stdin(Stdio::null()).output().unwrap();
    let stdout_mute = String::from_utf8_lossy(&out_mute.stdout);
    let stderr_mute = String::from_utf8_lossy(&out_mute.stderr);
    assert!(!out_mute.status.success(), "expected non-zero exit when one daemon is mute:\n{stdout_mute}");
    assert!(stderr_mute.contains("termd-0mute.sock:"), "expected mute failure on stderr:\n{stderr_mute}");
    assert!(stdout_mute.contains("termd-beta.sock:"), "expected beta still upgraded:\n{stdout_mute}");
    let g2_after_mute = g3d::client::Client::connect(&d2.socket, "test").unwrap().welcome.generation.unwrap_or(0);
    assert!(g2_after_mute > g2_after, "beta gen did not advance past mute listener ({g2_after} -> {g2_after_mute})");

    drop(_mute);
    drop(d1);
    drop(d2);
    let _ = std::fs::remove_dir_all(&dir);
}
