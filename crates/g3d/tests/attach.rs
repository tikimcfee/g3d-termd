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
/// claiming every terminal carried over.
#[test]
fn upgrade_says_so_when_the_namespace_ends_during_it() {
    let mut d = Daemon::start();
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
    // A client that never reads nor closes holds the old brain's drain open for its second.
    let _idle = Client::connect(&d.socket, "idle").unwrap();
    let out = d.dir.join("upgrade.out");
    let mut up = Command::new(env!("CARGO_BIN_EXE_g3d"))
        .arg("--socket")
        .arg(&d.socket)
        .args(["upgrade", "--holder"])
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(d.dir.join("upgrade.err")).unwrap())
        .spawn()
        .unwrap();
    let log = d.dir.join("daemon.log");
    let until = Instant::now() + Duration::from_secs(15);
    while !std::fs::read_to_string(&log).unwrap_or_default().contains("upgrade: handed over; closing") {
        assert!(Instant::now() < until, "no commit");
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { libc::kill(d.child.id() as i32, libc::SIGTERM) };
    let at = Instant::now();
    let st = loop {
        if let Some(st) = up.try_wait().unwrap() {
            break st;
        }
        assert!(at.elapsed() < Duration::from_secs(10), "g3d upgrade waits on a namespace that ended");
        std::thread::sleep(Duration::from_millis(20));
    };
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
