//! The brain: its start (the hold link's handshake, restoring every terminal), the socket side
//! (accepting connections, the handshake, routing requests and input to owner threads), and
//! the upgrade handoff. No terminal state lives here (DESIGN.md, "Threading").

use crate::env;
use crate::fds;
use crate::hold::{self, Hold, Told};
use crate::out::{ConnOut, reply_err, reply_ok, reply_wire_err};
use crate::owner::{self, Cmd, CreateSpec, Registry, Restored, TermOp, TermRef};
use crate::status::{self, Hub};
use g3d_wire::frame::{self, Frame, FrameDecoder, FrameError, ty};
use g3d_wire::msg::*;
use rustix::process::Signal;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot, watch};

/// The emulator: libghostty's version.
pub const ENGINE: &str = "libghostty-vt/1.0.1";
/// What a snapshot restores into: the engine plus its snapshot format (outside libghostty's ABI
/// promise, so a snapshot restores only into exactly this).
pub const SNAPSHOT_ENGINE: &str = "libghostty-vt/1.0.1 snapshot/1";

/// The engine this build's snapshots restore into (a test hook can name another: the cross-engine
/// handoff test).
pub fn snapshot_engine() -> String {
    #[cfg(feature = "test-hooks")]
    if crate::test_hooks_armed()
        && let Ok(p) = std::env::var("G3D_TERMD_TEST_ENGINE_FILE")
    {
        return std::fs::read_to_string(&p).map(|s| s.trim().to_owned()).unwrap_or_else(|_| SNAPSHOT_ENGINE.into());
    }
    SNAPSHOT_ENGINE.into()
}

/// Test hook: the brain's heartbeat to the holder stops (the watchdog test).
pub static WEDGED: AtomicBool = AtomicBool::new(false);

/// Only timer in the cut path: transport-only backstop for a socket that stopped draining.
const DRAIN_STALL_CAP: Duration = Duration::from_secs(1);

struct OutEntry {
    out: Arc<ConnOut>,
    /// Sanitized `HELLO.client` name (empty until `HELLO` is received).
    client: String,
}

pub struct Server {
    pub reg: Arc<Registry>,
    hold: Arc<Hold>,
    conns: AtomicUsize,
    next_conn: AtomicU64,
    create_lock: tokio::sync::Mutex<()>,
    uid: u32,
    /// Every open connection's queue and sanitized `HELLO.client`, for farewells and `ERROR restart`.
    outs: Mutex<HashMap<u64, OutEntry>>,
    accepting: watch::Sender<bool>,
    /// The running upgrade's inbox for the holder's `candidate`, `commit`, `upgrade_abort`.
    upgrade_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    upgrade_deadline: Duration,
    /// The status document: followers, rates, errors.
    pub hub: Arc<Hub>,
    /// Connections that only follow status (and ping): they don't keep an empty daemon alive.
    passive: AtomicUsize,
    env: Arc<env::Policy>,
    /// The namespace is leaving (`stop`, the holder's `SIGTERM`, the idle exit): `create` answers
    /// `busy` from here on. Set under `create_lock`, so a create already running has its terminal
    /// in the registry before the leaving ends every terminal.
    leaving: AtomicBool,
    /// True once an upgrade has received `commit` and is flushing `ERROR restart`: prevents
    /// connection teardown from sending spurious `Detach` owner events into sibling queues.
    committing: AtomicBool,
    /// The descriptors this brain holds that are no terminal's and no connection's, counted
    /// once at its start: what the arithmetic of its limit starts from (`room_for_another`).
    fd_base: u64,
}

impl Server {
    /// Client connections that keep the namespace alive: all but the status-only ones.
    fn active_conns(&self) -> usize {
        self.conns.load(SeqCst).saturating_sub(self.passive.load(SeqCst))
    }

    fn status_doc(&self) -> Status {
        self.hub.build(&self.reg, self.conns.load(SeqCst) as u64, self.env.status(), None)
    }

    /// The first step of leaving: no terminal is created from here on. A `create` that was
    /// running finishes first, so the ending of every terminal that follows includes its own; one
    /// that comes later is refused. Without it a create could land while the others were being
    /// ended (as long as a program takes to die of the close rule) and start a program in a
    /// namespace on its way out, whose subscribers would get no `exit`. `still`, checked with
    /// creates held off, lets the idle exit change its mind: a terminal made since it looked.
    /// Whether this brain is near its open-file limit, by arithmetic (no system call): what it
    /// holds for its terminals and connections against the limit.
    fn near_limit(&self) -> bool {
        let held = self.fd_base + self.conns.load(SeqCst) as u64 + self.reg.len() as u64 * fds::TERMINAL;
        fds::limit().saturating_sub(held) < fds::NEAR
    }

    /// Whether the namespace may grow by one terminal: `Err` says why not. A brain that starts
    /// with a namespace's terminals (after a crash, at an upgrade) holds more for each than one
    /// that has settled: its PTY, the two saved screens the holder hands over with it until its
    /// owner thread has restored from one, and that thread's wake. A namespace grown to what a
    /// settled brain can hold could not be taken back by the next one: owner threads found no
    /// descriptor for their wakes and their programs were hung up, or the brain could not start
    /// at all. So the count stops where the next start still fits.
    fn room_for_another(&self) -> Result<(), String> {
        let (limit, own, now) = (fds::limit(), self.fd_base + fds::START_RESERVE, self.reg.len() as u64);
        if own + (now + 1) * fds::TERMINAL_AT_START <= limit {
            return Ok(());
        }
        Err(format!(
            "this namespace holds {now} terminal(s) and can hold {}: an engine that starts with them (after a \
             crash, at an upgrade) needs {} descriptors for each while it takes them back (the PTY, two saved \
             screens, its wake) and {own} for itself, and its open-file limit is {limit}",
            limit.saturating_sub(own) / fds::TERMINAL_AT_START,
            fds::TERMINAL_AT_START
        ))
    }

    async fn stop_creating(&self, still: impl FnOnce() -> bool) -> bool {
        let _g = self.create_lock.lock().await;
        if !still() {
            return false;
        }
        self.leaving.store(true, SeqCst);
        true
    }

    fn snapshot_outs(&self) -> Vec<(u64, String, Arc<ConnOut>)> {
        self.outs.lock().unwrap().iter().map(|(&id, e)| (id, e.client.clone(), e.out.clone())).collect()
    }
}

/// Waits for `out`'s writer to flush its final frames and send `SHUT_WR`, or returns `false` if
/// no bytes move to the socket for `DRAIN_STALL_CAP` (restarting the bound whenever bytes move).
async fn wait_flushed_or_stalled(out: &ConnOut) -> bool {
    wait_flushed_or_stalled_for(out, DRAIN_STALL_CAP).await
}

async fn wait_flushed_or_stalled_for(out: &ConnOut, cap: Duration) -> bool {
    let mut flushed = out.subscribe_flushed();
    if *flushed.borrow_and_update() {
        return true;
    }
    let mut progress = out.subscribe_progress();
    let _ = *progress.borrow_and_update();
    let sleep = tokio::time::sleep(cap);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            res = flushed.changed() => {
                if res.is_err() || *flushed.borrow_and_update() {
                    return true;
                }
            }
            res = progress.changed() => {
                if res.is_ok() {
                    let _ = *progress.borrow_and_update();
                    sleep.as_mut().reset(tokio::time::Instant::now() + cap);
                } else {
                    return *flushed.borrow_and_update();
                }
            }
            () = &mut sleep => {
                return *flushed.borrow_and_update();
            }
        }
    }
}

/// Waits concurrently for every connection in `outs` to flush its final frames into its socket
/// (and send `SHUT_WR`), logging any connection that stops making write progress for
/// `DRAIN_STALL_CAP`.
async fn drain_outs(outs: &[(u64, String, Arc<ConnOut>)], context: &str) {
    let mut pending = tokio::task::JoinSet::new();
    for (id, client, out) in outs {
        if out.written_out() {
            continue;
        }
        let (id, client, out) = (*id, client.clone(), out.clone());
        pending.spawn(async move { (id, client, wait_flushed_or_stalled(&out).await) });
    }
    while let Some(res) = pending.join_next().await {
        if let Ok((id, client, false)) = res {
            let who = if client.is_empty() { "unnamed" } else { &client };
            crate::log(&format!(
                "{context}: connection {id} ({who}) stopped draining for {DRAIN_STALL_CAP:?}; closing"
            ));
        }
    }
}

/// The `ERROR` a connection gets when the namespace leaves on purpose (protocol 1.6): it is told
/// so, where a bare close would read like a crash until its reconnects found nothing. `reason` is
/// one of `exit_reason`'s values, the one the followers' last document carries.
fn exiting(reason: &str) -> Vec<u8> {
    let message = format!("the namespace is leaving ({reason}): its terminals are ended and nothing will listen here");
    frame::encode_json(ty::ERROR, 0, &WireError::new(code::EXITING, message))
}

/// Leaves: the holder gives the namespace's name up at once (the socket goes, the lock is
/// released), every connection hears it and why (`reason`, one of `exit_reason`'s values: status
/// followers in their last document, `exiting` and `exit_reason`; every other in an `ERROR`
/// `exiting`), and the holder ends the rest once this brain has gone. `why` is the logs' wording.
async fn end_namespace(srv: &Server, reason: &str, why: &str) -> ! {
    crate::log(&format!("exiting: {why}"));
    // Nothing new is served by a namespace that is leaving: a connection made now waits in the
    // backlog and sees the end, never a terminal created in a namespace about to go.
    let _ = srv.accepting.send(false);
    // The holder removes the socket and releases the namespace now, not when this brain has gone:
    // a client after this point finds nothing (ENOENT) and may start a new daemon at once.
    srv.hold.send(&json!({"m": "exit_namespace", "why": why}), &[]);
    let outs = srv.snapshot_outs();
    // A follower of the terminal set hears it in a `namespace` event, a follower of the status
    // document in its last document (both, for a connection that follows both: the event first),
    // and every other connection in an `ERROR`. Who followed is what each farewell says it told,
    // taken once: a connection that unfollowed between a check and its farewell would hear
    // nothing.
    let set_followers = srv.reg.feed.farewell(reason);
    let mut told: std::collections::HashSet<u64> =
        srv.hub.farewell(&srv.reg, srv.conns.load(SeqCst) as u64, srv.env.status(), reason).into_iter().collect();
    for (id, o) in &set_followers {
        told.insert(*id);
        o.close_after_drain();
    }
    for (id, _, o) in &outs {
        if !told.contains(id) {
            // Behind everything already queued for it: a subscriber's `exit` and `closed` come first.
            o.frame_and_close_after_drain(exiting(reason));
        }
    }
    // Gone once each has its last frame in its socket (it reads it after this process has left);
    // a peer whose socket buffer stopped draining doesn't keep the namespace past DRAIN_STALL_CAP.
    drain_outs(&outs, "exit").await;
    std::process::exit(0);
}

/// `g3d-termd --brain`: take what the holder hands over, restore every terminal, serve.
pub fn brain(args: crate::Args, fd: i32, ns: Option<String>, socket: PathBuf, log_path: PathBuf) -> ! {
    // Before this brain opens anything of its own.
    let inherited = fds::inherited(fd);
    g3d_hold::log::set_role("brain");
    g3d_hold::log::set_file(&log_path, args.log_max_bytes);
    // All a brain is meant to inherit is its hold link: what the holder hands it comes over that.
    // Anything more is the holder's, open here by mistake (a PTY that then never hangs up).
    match inherited {
        Some(v) if !v.is_empty() => crate::log(&format!(
            "open files: started with {} descriptor(s) beyond stdio and the hold link, which the holder \
             should have kept to itself: {:?}",
            v.len(),
            &v[..v.len().min(32)]
        )),
        Some(_) => {}
        None => crate::log("open files: /dev/fd can't be listed; what this brain inherited is unknown"),
    }
    // SAFETY: plain signal dispositions, set before any other thread exists.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: PR_SET_NAME with a NUL-terminated name of at most 16 bytes.
        unsafe { libc::prctl(libc::PR_SET_NAME, c"g3d-termd-brain".as_ptr()) };
        // The restartable process is the one the kernel's OOM killer should pick.
        let cur: i32 =
            std::fs::read_to_string("/proc/self/oom_score_adj").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let want = (cur + args.brain_oom_score_adj).clamp(-1000, 1000);
        if let Err(e) = std::fs::write("/proc/self/oom_score_adj", want.to_string()) {
            crate::log(&format!("oom_score_adj {want}: {e}"));
        }
    }
    #[cfg(feature = "test-hooks")]
    let test_hooks = crate::test_hooks_armed();
    #[cfg(feature = "test-hooks")]
    if test_hooks
        && let Ok(p) = std::env::var("G3D_TERMD_TEST_BRAIN_FAIL_FILE")
        && std::path::Path::new(&p).exists()
    {
        crate::log(&format!("test hook: {p} exists; this brain exits at start"));
        std::process::exit(3);
    }
    #[cfg(feature = "test-hooks")]
    if test_hooks
        && let Ok(p) = std::env::var("G3D_TERMD_TEST_BRAIN_HANG_FILE")
        && std::path::Path::new(&p).exists()
    {
        let ms: Option<u64> = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse().ok());
        if let Some(ms) = ms.filter(|&ms| ms > 0) {
            crate::log(&format!("test hook: {p} exists; this brain pauses {ms} ms before serving"));
            std::thread::sleep(Duration::from_millis(ms));
        } else {
            crate::log(&format!("test hook: {p} exists; this brain hangs before serving"));
            loop {
                std::thread::park();
            }
        }
    }
    // The holder starts every process with the soft open-file limit the daemon was started with,
    // this brain too. It holds each terminal's PTY master and its owner thread's wake, and every
    // client connection: a shell's limit (256 on macOS) is about eighty terminals.
    match g3d_hold::raise_nofile() {
        Ok(l) => {
            crate::log(&l.said());
            env::set_starter_nofile(l.was);
        }
        Err(e) => crate::log(&format!("open files: the soft limit can't be read ({e})")),
    }
    let engine = snapshot_engine();
    let mut start = hold::start(fd, &engine);
    let w = &start.hold.welcome;
    crate::log(&format!(
        "{} brain (generation {}{}) for holder pid {}; {} terminal(s) to restore",
        crate::VERSION,
        w.generation,
        if w.candidate { ", upgrade candidate" } else { "" },
        w.holder_pid,
        start.terms.len()
    ));
    let candidate = w.candidate;
    crate::out::set_limits(args.lossy_queue, args.block_high, args.block_low);
    let locale_fill = env::locale_fill(args.fill_locale);
    let mut warnings = Vec::new();
    if args.fill_locale && locale_fill.is_none() {
        warnings.push("no UTF-8 locale loads here: terminals that set none get none".to_owned());
    }
    let env_policy = env::Policy::new(
        args.env_source,
        env::Settings {
            scrub: env::SCRUB.iter().map(|s| s.to_string()).chain(args.env_scrub.iter().cloned()).collect(),
            shell: args.shell.clone(),
            login_shell: args.login_shell,
            locale_fill,
            login_path: env::login_path(),
            config: args.config.clone(),
            term: args.term.clone(),
            socket: socket.display().to_string(),
            version: crate::VERSION.to_owned(),
        },
        Duration::from_millis(args.env_manager_timeout_ms),
        warnings,
    );
    let env_policy = Arc::new(env_policy);
    let errors = Arc::new(status::Errors::new(args.status_errors));
    let reg = Registry::new(
        owner::Config {
            ns,
            default_scrollback: args.scrollback.min(args.max_scrollback),
            max_scrollback: args.max_scrollback,
            #[cfg(feature = "test-hooks")]
            test_hooks,
            snapshot_interval: Duration::from_millis(args.snapshot_interval_ms),
            kill_grace: Duration::from_secs(args.kill_grace),
            engine,
            input_max: args.input_buffer,
            paste_timeout: Duration::from_millis(args.paste_timeout_ms),
            env: env_policy.clone(),
            terminals_follow_queue: args.terminals_follow_queue,
            ended_ring: args.ended_ring.min(g3d_hold::ENDED_RING_MAX),
        },
        start.hold.clone(),
        start.marks.clone(),
        errors.clone(),
    );
    let terms = std::mem::take(&mut start.terms);
    let exited: Vec<String> = terms.iter().filter(|t| t.exit.is_some()).map(|t| t.id.clone()).collect();
    let restored = owner::restore(&reg, terms);
    let mut counts = [0usize; 3];
    let mut unseen_total = 0u64;
    let mut not_exact = Vec::new();
    for (id, r) in &restored {
        match r {
            Ok((how, unseen)) => {
                counts[*how as usize] += 1;
                unseen_total += unseen;
                if *how != Restored::Exact && !exited.contains(id) {
                    not_exact.push(id.clone());
                }
            }
            Err(e) => {
                crate::log(&format!("terminal {id}: could not be restored: {e}"));
                errors.record("restore", Some(id), format!("could not be restored: {e}"));
                not_exact.push(id.clone());
            }
        }
    }
    if !restored.is_empty() {
        crate::log(&format!(
            "restored {} terminal(s): {} exact, {} from snapshots, {} blank; {unseen_total} B unseen",
            restored.len(),
            counts[Restored::Exact as usize],
            counts[Restored::Snapshot as usize],
            counts[Restored::Blank as usize]
        ));
    }
    let restored_counts = RestoredCounts {
        exact: counts[Restored::Exact as usize] as u64,
        snapshot: counts[Restored::Snapshot as usize] as u64,
        blank: counts[Restored::Blank as usize] as u64,
    };
    let last_start = BrainStart {
        reason: w.reason.clone(),
        at: w.at,
        exit: w.exit.clone(),
        failed_at: w.failed_at,
        restored: restored_counts,
        unseen: unseen_total,
    };
    if let Some(why) = &w.upgrade_failed {
        errors.record_at(
            "upgrade_failed",
            None,
            format!("a holder upgrade did not happen: {why}; this holder carries on"),
            w.at,
        );
    }
    if let Some(since) = w.failed_at {
        let secs = w.at.saturating_sub(since) / 1000;
        errors.record_at(
            "brain_failed",
            None,
            format!(
                "no termd engine ran for {secs} s: the brain kept failing and was marked failed (the shells were \
                 frozen once their output filled); see the log"
            ),
            w.at,
        );
    }
    if matches!(w.reason.as_str(), "crash" | "watchdog") {
        let how = match &w.exit {
            Some(ExitStatus { signal: Some(s), .. }) => format!(" (SIG{s})"),
            Some(ExitStatus { code: Some(c), .. }) => format!(" (code {c})"),
            _ => String::new(),
        };
        let what = if w.reason == "watchdog" { "was killed by the watchdog" } else { "crashed" };
        errors.record_at(
            &format!("brain_{}", w.reason),
            None,
            format!(
                "termd's engine {what}{how}; screens restored: {} exact, {} from snapshots, {} blank; {unseen_total} B unseen",
                restored_counts.exact, restored_counts.snapshot, restored_counts.blank
            ),
            w.at,
        );
    }
    let info = status::BrainInfo {
        ns: reg.cfg.ns.clone(),
        socket: socket.display().to_string(),
        log: log_path.display().to_string(),
        instance: w.instance.clone(),
        holder_started_at: w.started_at,
        holder_pid: w.holder_pid,
        holder_version: w.holder_version.clone(),
        hold: w.hold,
        generation: w.generation,
        started_at: status::ms_now(),
        restarts: w.restarts,
        last_start,
        snapshot_interval_ms: args.snapshot_interval_ms,
        trees: w.trees.clone(),
        holder_upgrades: w.upgrades,
    };
    let hub = Hub::new(
        info,
        status::Settings {
            interval: Duration::from_millis(args.status_interval_ms),
            min: Duration::from_millis(args.status_min_interval_ms),
            max: Duration::from_millis(args.status_max_interval_ms.max(args.status_min_interval_ms)),
            keepalive: Duration::from_millis(args.status_keepalive_ms),
            rate_window: Duration::from_millis(args.status_rate_window_ms.max(1)),
        },
        errors,
        w.leftovers.clone(),
        args.status_closes,
    );
    // The holder's death ends every tree. A systemd service's manager does that for the holder
    // (its cgroup), and this brain, which outlives it by a moment, does it too: at once for a
    // cgroup, and the only way for a session (DESIGN.md, "Process trees").
    {
        let (hub, reg, grace) = (hub.clone(), reg.clone(), Duration::from_secs(args.kill_grace));
        hold::on_holder_gone(Box::new(move || {
            let trees = hub.all_trees(&reg);
            crate::log(&format!("the holder is gone: ending {} terminal tree(s) by the close rule", trees.len()));
            let t = &hub.info.trees;
            let mut pids = Vec::new();
            for tree in &trees {
                t.signal(tree, libc::SIGHUP);
                pids.extend(t.signal(tree, libc::SIGTERM).into_iter().map(|p| p.pid));
            }
            g3d_hold::tree::wait_gone(&pids, Instant::now() + grace);
            for tree in &trees {
                let left = t.signal(tree, libc::SIGKILL);
                if !left.is_empty() {
                    let who: Vec<String> = left.iter().map(|p| format!("{} {}", p.pid, p.comm)).collect();
                    crate::log(&format!("outlived SIGHUP and SIGTERM; SIGKILL: {}", who.join(", ")));
                }
            }
        }));
    }
    if candidate {
        if !not_exact.is_empty() {
            let why = format!("terminals not handed over exactly: {}", not_exact.join(", "));
            crate::log(&format!("upgrade candidate refuses: {why}"));
            start.hold.send(&json!({"m": "upgrade_abort", "why": why}), &[]);
            std::process::exit(1);
        }
        // Test hook: pause the candidate after `terms_done` validation before sending `ready`,
        // writing `"validating\n"` to `G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE` and reading one
        // control byte from `G3D_TERMD_TEST_CANDIDATE_HOLD_FILE` (`'a'` -> `upgrade_abort` + exit,
        // anything else / EOF -> proceed to `ready`).
        #[cfg(feature = "test-hooks")]
        if test_hooks
            && let Ok(hold_path) = std::env::var("G3D_TERMD_TEST_CANDIDATE_HOLD_FILE")
            && std::path::Path::new(&hold_path).exists()
        {
            use std::io::{Read, Write};
            if let Ok(entered_path) = std::env::var("G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE")
                && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&entered_path)
            {
                let _ = f.write_all(b"validating\n");
            }
            let mut b = [0u8; 1];
            let n = std::fs::File::open(&hold_path).ok().and_then(|mut f| f.read(&mut b).ok()).unwrap_or(0);
            if n > 0 && b[0] == b'a' {
                let why = "test hook aborted candidate during validation";
                crate::log(&format!("upgrade candidate refuses: {why}"));
                start.hold.send(&json!({"m": "upgrade_abort", "why": why}), &[]);
                std::process::exit(1);
            }
        }
        start.hold.send(&json!({"m": "ready"}), &[]);
        // Test hook: a candidate that dies after the running brain was told to commit.
        #[cfg(feature = "test-hooks")]
        if test_hooks
            && let Ok(p) = std::env::var("G3D_TERMD_TEST_CANDIDATE_DIES_FILE")
            && std::path::Path::new(&p).exists()
        {
            crate::log(&format!("test hook: {p} exists; this candidate dies 100 ms after ready"));
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: ending this process on purpose.
                unsafe { libc::raise(libc::SIGKILL) };
            });
        }
    }
    let to_owner = {
        let reg = reg.clone();
        move |h: u32, told: Told| route_hold_told(&reg, h, told)
    };
    start.wait_go(&to_owner);
    reg.go();
    let listener = std::os::unix::net::UnixListener::from(std::mem::replace(&mut start.listener, dup_null()));
    let (hold, ctl) = start.spawn_reader(Box::new(to_owner));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("termd-io")
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            crate::log(&format!("runtime: {e}"));
            std::process::exit(1)
        });
    let heartbeat = if args.brain_watchdog == 0 {
        Duration::from_secs(5)
    } else {
        Duration::from_millis((args.brain_watchdog * 1000 / 6).clamp(100, 5000))
    };
    rt.block_on(run(
        listener,
        reg,
        hold,
        ctl,
        Duration::from_secs(args.idle_exit),
        heartbeat,
        Duration::from_secs(args.upgrade_deadline),
        hub,
        env_policy,
    ));
    std::process::exit(0);
}

fn dup_null() -> rustix::fd::OwnedFd {
    rustix::fs::open("/dev/null", rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC, rustix::fs::Mode::empty())
        .expect("/dev/null")
}

#[allow(clippy::too_many_arguments)]
async fn run(
    listener: std::os::unix::net::UnixListener,
    reg: Arc<Registry>,
    hold: Arc<Hold>,
    mut ctl: hold::Ctl,
    idle_exit: Duration,
    heartbeat: Duration,
    upgrade_deadline: Duration,
    hub: Arc<Hub>,
    env: Arc<env::Policy>,
) {
    listener.set_nonblocking(true).expect("nonblocking listener");
    // SAFETY: the registration owns the listener, so its descriptor is open for as long as it is
    // registered.
    let listener = unsafe { AsyncFd::register_with_interest(listener, Interest::READABLE) }.expect("tokio listener");
    let mut spare = fds::Spare::new();
    // What this brain holds of its own, now that its terminals are restored and settled and no
    // one is connected: everything open but theirs. (Where descriptors can't be listed, a guess
    // on the generous side.)
    let fd_base = match fds::open_now() {
        Some(open) => open.saturating_sub(reg.len() as u64 * fds::TERMINAL),
        None => 32,
    };
    crate::log(&format!(
        "open files: {fd_base} of this brain's own beside {} terminal(s), limit {}",
        reg.len(),
        fds::limit()
    ));
    let (accepting, mut accepting_rx) = watch::channel(true);
    let srv = Arc::new(Server {
        reg,
        hold,
        conns: AtomicUsize::new(0),
        next_conn: AtomicU64::new(1),
        create_lock: tokio::sync::Mutex::new(()),
        uid: rustix::process::getuid().as_raw(),
        outs: Mutex::new(HashMap::new()),
        accepting,
        upgrade_tx: Mutex::new(None),
        upgrade_deadline,
        hub,
        passive: AtomicUsize::new(0),
        env,
        leaving: AtomicBool::new(false),
        committing: AtomicBool::new(false),
        fd_base,
    });

    // The status tick: rate samples always; with followers, one document per tick to each one due.
    {
        let srv = srv.clone();
        tokio::spawn(async move {
            loop {
                let next = srv.hub.tick(&srv.reg, srv.conns.load(SeqCst) as u64, || srv.env.status());
                tokio::select! {
                    _ = tokio::time::sleep(next) => {}
                    _ = srv.hub.joined() => {}
                }
            }
        });
    }
    // The session environment's source, found before the first terminal asks for it (so the
    // status document names it, and an unreachable user manager shows up at once).
    {
        let env = srv.env.clone();
        tokio::task::spawn_blocking(move || env.probe());
    }

    // The heartbeat: the holder's watchdog aborts a brain that goes quiet.
    {
        let srv = srv.clone();
        tokio::spawn(async move {
            loop {
                if !WEDGED.load(SeqCst) {
                    srv.hold.send(&json!({"m": "alive"}), &[]);
                }
                tokio::time::sleep(heartbeat).await;
            }
        });
    }

    // The holder's word: shutdown (SIGTERM to the holder), and an upgrade's steps.
    {
        let srv = srv.clone();
        tokio::spawn(async move {
            while let Some(m) = ctl.recv().await {
                match g3d_hold::link::name(&m) {
                    "shutdown" => {
                        srv.stop_creating(|| true).await;
                        crate::log(&format!(
                            "the holder is ending the namespace: killing {} terminal(s)",
                            srv.reg.len()
                        ));
                        owner::kill_all(&srv.reg).await;
                        end_namespace(&srv, exit_reason::SIGTERM, "SIGTERM").await;
                    }
                    "candidate" | "commit" | "upgrade_abort" => {
                        if let Some(tx) = srv.upgrade_tx.lock().unwrap().as_ref() {
                            let _ = tx.send(m);
                        }
                    }
                    "killed" => srv.hub.closed(&m),
                    "leftover" => {
                        if let Some(l) = hold::Leftover::from_msg(&m) {
                            srv.hub.leftover(l);
                        }
                    }
                    "leftover_gone" => {
                        srv.hub.leftover_gone(m.get("handle").and_then(Value::as_u64).unwrap_or(0) as u32)
                    }
                    other => crate::log(&format!("hold link: unexpected {other:?}")),
                }
            }
        });
    }

    if !idle_exit.is_zero() {
        let srv = srv.clone();
        tokio::spawn(async move {
            let mut idle_since: Option<Instant> = None;
            loop {
                tokio::time::sleep(Duration::from_millis(500).min(idle_exit)).await;
                // A leftover keeps the namespace: its end would end the person's job.
                if srv.reg.len() == 0 && srv.active_conns() == 0 && !srv.hub.has_leftovers() {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    let idle = || srv.reg.len() == 0 && srv.active_conns() == 0 && !srv.hub.has_leftovers();
                    if since.elapsed() >= idle_exit && srv.stop_creating(idle).await {
                        end_namespace(
                            &srv,
                            exit_reason::IDLE,
                            &format!(
                                "idle (no terminals, no leftovers and no connections but followers for \
                                 {idle_exit:?})"
                            ),
                        )
                        .await;
                    }
                } else {
                    idle_since = None;
                }
            }
        });
    }

    let (mut refused, mut said) = (0u64, None);
    loop {
        if !*accepting_rx.borrow_and_update() {
            // An upgrade's cut: new connections wait in the backlog for the next brain.
            let _ = accepting_rx.changed().await;
            continue;
        }
        let mut ready = tokio::select! {
            r = listener.readable() => match r {
                Ok(ready) => ready,
                Err(e) => {
                    crate::log(&format!("the listening socket: {e}"));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = accepting_rx.changed() => continue,
        };
        // Near the limit a `create` in flight could take the descriptor a refusal gives up for a
        // moment (the PTY the holder hands back lands whenever it lands): it finishes first.
        let no_create = if srv.near_limit() { Some(srv.create_lock.lock().await) } else { None };
        let accepted = ready.try_io(|l| spare.accept(l.get_ref(), || no_descriptors(&srv)));
        drop(no_create);
        match accepted {
            // Nothing waits after all.
            Err(_) => {}
            Ok(Ok(fds::Accepted::Conn(stream))) => {
                let stream = stream.set_nonblocking(true).and_then(|()| UnixStream::from_std(stream));
                match stream {
                    Ok(stream) => {
                        let srv = srv.clone();
                        srv.conns.fetch_add(1, SeqCst);
                        tokio::spawn(async move {
                            conn_task(&srv, stream).await;
                            srv.conns.fetch_sub(1, SeqCst);
                        });
                    }
                    Err(e) => crate::log(&format!("a new connection: {e}")),
                }
            }
            Ok(Ok(fds::Accepted::Refused)) => {
                refused += 1;
                // Said once a second at most: a client that retries is not a log line each time.
                if said.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(1)) {
                    let message = format!(
                        "refused {refused} connection(s) so far: no descriptor for another (open files: limit {})",
                        fds::limit()
                    );
                    crate::log(&message);
                    srv.hub.errors.record(code::NO_DESCRIPTORS, None, message);
                    said = Some(Instant::now());
                }
            }
            Ok(Err(e)) => {
                crate::log(&format!("accept: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// The `ERROR` a connection gets when the brain has no descriptor for it (protocol 1.6).
fn no_descriptors(srv: &Server) -> Vec<u8> {
    let message = format!(
        "this daemon has no descriptor for another connection: its open-file limit is {} ({} connection(s), {} \
         terminal(s)); one that closes frees one",
        fds::limit(),
        srv.conns.load(SeqCst),
        srv.reg.len()
    );
    frame::encode_json(ty::ERROR, 0, &WireError::new(code::NO_DESCRIPTORS, message))
}

struct SubEntry {
    term: Arc<TermRef>,
    /// (1.15/1.16) Shared accumulating `FRAME_ACK` counter for `Mode::Cells` subscriptions (`None`
    /// for `raw`/`none`). Socket adds `count as u32` (saturating) and wakes `term` only when the
    /// previous count was `0`.
    frame_acks: Option<Arc<AtomicU32>>,
}

struct Conn {
    id: u64,
    out: Arc<ConnOut>,
    hello: bool,
    /// The protocol `[major, minor]` this client announced in `HELLO`.
    proto: [u32; 2],
    /// The peer's `HELLO.client` name (passed to owner threads for `OwnerInfo`).
    client: String,
    subs: HashMap<u32, SubEntry>,
    /// The peer's pid, from its credentials.
    pid: Option<u32>,
    /// Counted in `Server::passive`: it follows status or the terminal set and has done nothing
    /// but follow, unfollow, ask for status and ping.
    passive: bool,
    /// It has asked for something other than those.
    active: bool,
    /// Per terminal, the last paste chunk sent on: answered once its bytes are in the input
    /// buffer. The next chunk waits for it, so at most one chunk per terminal waits in termd.
    pasting: HashMap<u32, oneshot::Receiver<bool>>,
    /// (1.10, feature `suspend`) Connection-wide suspend flag set by `Op::Suspend { all: true }`,
    /// orthogonal to per-handle suspend and inherited by new subscriptions on this connection.
    conn_suspended: bool,
}

enum Flow {
    Continue,
    Close,
}

fn fatal(out: &ConnOut, code: &str, message: impl Into<String>) -> Flow {
    out.frame_and_close_after_drain(frame::encode_json(ty::ERROR, 0, &WireError::new(code, message)));
    Flow::Close
}

async fn conn_task(srv: &Arc<Server>, stream: UnixStream) {
    let out = ConnOut::new();
    let pid = match stream.peer_cred() {
        Ok(c) if c.uid() == srv.uid => c.pid().and_then(|p| u32::try_from(p).ok()),
        Ok(c) => {
            crate::log(&format!("refused a connection from uid {}", c.uid()));
            fatal(&out, code::AUTH, "this daemon serves its own user only");
            let (_, wr) = stream.into_split();
            out.run_writer(wr).await;
            return;
        }
        // macOS answers getpeereid with ENOTCONN once the client has closed (a probe that only
        // connects); Linux's SO_PEERCRED still answers. Either way there is no one to serve.
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => return,
        Err(e) => {
            crate::log(&format!("peer credentials: {e}"));
            return;
        }
    };
    let (mut rd, wr) = stream.into_split();
    let writer = {
        let out = out.clone();
        tokio::spawn(async move { out.run_writer(wr).await })
    };
    let mut c = Conn {
        id: srv.next_conn.fetch_add(1, SeqCst),
        out: out.clone(),
        hello: false,
        proto: [0, 0],
        client: String::new(),
        subs: HashMap::new(),
        pid,
        passive: false,
        active: false,
        pasting: HashMap::new(),
        conn_suspended: false,
    };
    srv.outs.lock().unwrap().insert(c.id, OutEntry { out: out.clone(), client: String::new() });
    struct OutsGuard<'a> {
        srv: &'a Server,
        id: u64,
    }
    impl Drop for OutsGuard<'_> {
        fn drop(&mut self) {
            self.srv.outs.lock().unwrap().remove(&self.id);
        }
    }
    let _outs_guard = OutsGuard { srv, id: c.id };
    let mut dec = FrameDecoder::default();
    let mut buf = vec![0u8; 64 * 1024];
    'conn: loop {
        let n = tokio::select! {
            r = rd.read(&mut buf) => match r {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            },
            () = out.wait_flushed() => break,
        };
        dec.feed(&buf[..n]);
        loop {
            match dec.next_frame() {
                Ok(None) => break,
                Ok(Some(f)) => {
                    if let Flow::Close = handle_frame(srv, &mut c, f).await {
                        break 'conn;
                    }
                }
                Err(e @ FrameError::TooLarge { .. }) => {
                    fatal(&out, code::TOO_LARGE, e.to_string());
                    break 'conn;
                }
                Err(e) => {
                    fatal(&out, code::BAD_FRAME, e.to_string());
                    break 'conn;
                }
            }
            if out.is_closed() {
                break 'conn;
            }
        }
    }
    drop(rd);
    // Mark `close_after_drain` now so a racing `upgrade` or `end_namespace` drains any queued
    // replies without appending `ERROR restart` / `ERROR exiting` behind them, and keep `c.id`
    // in `srv.outs` (via `_outs_guard`) until `writer` finishes.
    out.close_after_drain();
    srv.hub.conn_closed(c.id);
    srv.reg.feed.unfollow(c.id);
    if c.passive {
        srv.passive.fetch_sub(1, SeqCst);
    }
    if !srv.committing.load(SeqCst) {
        for entry in c.subs.values() {
            owner::detach(&entry.term, c.id);
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
}

async fn handle_frame(srv: &Arc<Server>, c: &mut Conn, f: Frame) -> Flow {
    if !c.hello {
        if f.ty != ty::HELLO {
            return fatal(&c.out, code::BAD_FRAME, format!("frame type {:#04x} before HELLO", f.ty));
        }
        let hello: Hello = match serde_json::from_slice(&f.payload) {
            Ok(h) => h,
            Err(e) => return fatal(&c.out, code::BAD_FRAME, format!("HELLO: {e}")),
        };
        if hello.proto[0] != PROTO[0] {
            return fatal(
                &c.out,
                code::VERSION,
                format!("daemon speaks {}.x; client sent {}.{}", PROTO[0], hello.proto[0], hello.proto[1]),
            );
        }
        c.hello = true;
        c.proto = hello.proto;
        c.client = g3d_wire::sanitize_client(&hello.client);
        if let Some(entry) = srv.outs.lock().unwrap().get_mut(&c.id) {
            entry.client = c.client.clone();
        }
        srv.hub.conn_open(c.id, &c.client, c.pid);
        let hw = &srv.hold.welcome;
        let w = Welcome {
            proto: PROTO,
            daemon: crate::VERSION.into(),
            engine: ENGINE.into(),
            ns: srv.reg.cfg.ns.clone(),
            pid: Some(std::process::id()),
            features: DAEMON_FEATURES.iter().map(|s| s.to_string()).collect(),
            max_frame: frame::DEFAULT_MAX_FRAME as u64,
            instance: Some(hw.instance.clone()),
            generation: Some(hw.generation),
            holder: Some(HolderInfo { pid: hw.holder_pid, version: hw.holder_version.clone() }),
            conn: Some(c.id),
        };
        c.out.frame(frame::encode_json(ty::WELCOME, 0, &w));
        return Flow::Continue;
    }
    match f.ty {
        ty::REQUEST => handle_request(srv, c, &f.payload).await,
        ty::INPUT => {
            let err = |code: &str, msg: String| {
                c.out.frame(frame::encode_json(ty::EVENT, f.stream, &Event::Error { code: code.into(), message: msg }));
            };
            match c.subs.get(&f.stream) {
                Some(entry) => {
                    let cmd = Cmd { conn: c.id, out: c.out.clone(), req: 0, op: TermOp::Input(f.payload), done: None };
                    if entry.term.send(cmd).is_err() {
                        c.subs.remove(&f.stream);
                        err(code::NO_TERMINAL, format!("handle {} is closed", f.stream));
                    }
                }
                None if srv.reg.by_handle(f.stream).is_some() => {
                    err(code::NOT_SUBSCRIBED, format!("INPUT for handle {} without a subscription", f.stream))
                }
                None => err(code::NO_TERMINAL, format!("no terminal with handle {}", f.stream)),
            }
            Flow::Continue
        }
        ty::FRAME_ACK => {
            let Some(count) = g3d_wire::parse_frame_ack(&f.payload) else {
                return fatal(
                    &c.out,
                    code::BAD_FRAME,
                    format!("FRAME_ACK payload must be a non-zero u16 (got {} byte(s))", f.payload.len()),
                );
            };
            if let Some(entry) = c.subs.get(&f.stream)
                && let Some(frame_acks) = &entry.frame_acks
                && owner::add_frame_ack(frame_acks, count)
            {
                entry.term.wake();
            }
            Flow::Continue
        }
        ty::HELLO => fatal(&c.out, code::BAD_FRAME, "a second HELLO"),
        other => fatal(&c.out, code::BAD_FRAME, format!("unknown frame type {other:#04x}")),
    }
}

/// Sends `op` to a terminal's owner thread and waits until it has answered.
async fn to_owner(c: &Conn, t: &TermRef, req: u64, op: TermOp) -> bool {
    let (tx, rx) = oneshot::channel();
    let cmd = Cmd { conn: c.id, out: c.out.clone(), req, op, done: Some(tx) };
    if t.send(cmd).is_err() {
        reply_err(&c.out, req, code::NO_TERMINAL, format!("terminal {} is gone", t.id));
        return false;
    }
    match rx.await {
        Ok(ok) => ok,
        Err(_) => {
            reply_err(&c.out, req, code::NO_TERMINAL, format!("terminal {} failed while handling the request", t.id));
            false
        }
    }
}

/// The terminal a handle-addressed op names, if this connection subscribes to it.
fn subscribed<'a>(srv: &Server, c: &'a Conn, req: u64, handle: u32) -> Option<&'a Arc<TermRef>> {
    match c.subs.get(&handle) {
        Some(entry) => Some(&entry.term),
        None => {
            if srv.reg.by_handle(handle).is_some() {
                reply_err(&c.out, req, code::NOT_SUBSCRIBED, format!("not subscribed to handle {handle}"));
            } else {
                reply_err(&c.out, req, code::NO_TERMINAL, format!("no terminal with handle {handle}"));
            }
            None
        }
    }
}

fn by_id(srv: &Server, c: &Conn, req: u64, id: &str) -> Option<Arc<TermRef>> {
    let t = srv.reg.by_id(id);
    if t.is_none() {
        reply_err(&c.out, req, code::NO_TERMINAL, format!("no terminal {id:?}"));
    }
    t
}

async fn handle_request(srv: &Arc<Server>, c: &mut Conn, payload: &[u8]) -> Flow {
    let v: serde_json::Value = match serde_json::from_slice(payload) {
        Ok(v @ serde_json::Value::Object(_)) => v,
        Ok(_) => return fatal(&c.out, code::BAD_FRAME, "REQUEST payload is not a JSON object"),
        Err(e) => return fatal(&c.out, code::BAD_FRAME, format!("REQUEST: {e}")),
    };
    let Some(req) = v.get("req").and_then(|r| r.as_u64()) else {
        return fatal(&c.out, code::BAD_FRAME, "REQUEST without an integer req");
    };
    let Some(op) = v.get("op").and_then(|o| o.as_str()).map(str::to_owned) else {
        reply_err(&c.out, req, code::BAD_REQUEST, "REQUEST without an op");
        return Flow::Continue;
    };
    if !KNOWN_OPS.contains(&op.as_str()) {
        reply_err(&c.out, req, code::UNKNOWN_OP, format!("unknown op {op:?}"));
        return Flow::Continue;
    }
    let r: Request = match serde_json::from_value(v) {
        Ok(r) => r,
        Err(e) => {
            reply_err(&c.out, req, code::BAD_REQUEST, format!("{op}: {e}"));
            return Flow::Continue;
        }
    };
    let following =
        matches!(r.op, Op::StatusFollow(_) | Op::StatusUnfollow | Op::TerminalsFollow | Op::TerminalsUnfollow);
    if !following && !matches!(r.op, Op::Ping | Op::Status) && !c.active {
        // Before the op runs, so an op that keeps the namespace counts from its start (the arms
        // that answer early are all of this kind); a follow or unfollow counts after it.
        c.active = true;
        count_passive(srv, c);
    }
    match r.op {
        Op::Ping => reply_ok(&c.out, req, &Empty {}),
        Op::Status => reply_ok(&c.out, req, &StatusReply { status: srv.status_doc() }),
        Op::StatusFollow(f) => {
            let interval = srv.hub.clamp(f.interval_ms);
            reply_ok(&c.out, req, &StatusFollowReply { interval_ms: interval.as_millis() as u64 });
            srv.hub.follow(c.id, c.out.clone(), interval);
        }
        Op::StatusUnfollow => {
            srv.hub.unfollow(c.id);
            reply_ok(&c.out, req, &Empty {});
        }
        Op::TerminalsFollow => srv.reg.feed.follow(c.id, &c.out, req),
        Op::TerminalsUnfollow => {
            srv.reg.feed.unfollow(c.id);
            reply_ok(&c.out, req, &Empty {});
        }
        Op::List => {
            let terminals = srv.reg.all().iter().map(|t| t.info.lock().unwrap().clone()).collect();
            reply_ok(&c.out, req, &ListReply { terminals });
        }
        Op::Create(cr) => {
            let adopt = cr.if_exists == Some(IfExists::Adopt);
            let spec = match CreateSpec::from_request(cr, &srv.reg.cfg) {
                Ok(s) => s,
                Err(e) => {
                    reply_err(&c.out, req, &e.code, e.message);
                    return Flow::Continue;
                }
            };
            let _g = srv.create_lock.lock().await;
            if srv.reg.upgrading.load(SeqCst) {
                reply_err(&c.out, req, code::BUSY, "termd is upgrading; create after it");
                return Flow::Continue;
            }
            if srv.leaving.load(SeqCst) {
                reply_err(&c.out, req, code::BUSY, "the namespace is leaving; nothing is created in it");
                return Flow::Continue;
            }
            if let Some(t) = srv.reg.by_id(&spec.id) {
                if adopt {
                    let i = t.info.lock().unwrap().clone();
                    reply_ok(
                        &c.out,
                        req,
                        &CreateReply {
                            id: i.id,
                            handle: i.handle,
                            pid: i.pid,
                            created: false,
                            cols: i.cols,
                            rows: i.rows,
                            argv: i.argv,
                            login: t.login,
                            cwd: i.cwd,
                        },
                    );
                } else {
                    reply_err(&c.out, req, code::EXISTS, format!("terminal {:?} exists", spec.id));
                }
                return Flow::Continue;
            }
            if let Err(why) = srv.room_for_another() {
                srv.hub.errors.record(code::TOO_MANY, Some(&spec.id), why.clone());
                reply_err(&c.out, req, code::TOO_MANY, why);
                return Flow::Continue;
            }
            let (id, cols, rows) = (spec.id.clone(), spec.cols, spec.rows);
            match owner::create(&srv.reg, spec).await {
                Ok((t, pid)) => {
                    let i = t.info.lock().unwrap().clone();
                    reply_ok(
                        &c.out,
                        req,
                        &CreateReply {
                            id,
                            handle: t.handle,
                            pid,
                            created: true,
                            cols,
                            rows,
                            argv: i.argv,
                            login: t.login,
                            cwd: i.cwd,
                        },
                    )
                }
                Err(e) => {
                    crate::log(&format!("create {id}: {e}"));
                    srv.hub.errors.record(&e.code, Some(&id), e.message.clone());
                    reply_err(&c.out, req, &e.code, e.message);
                }
            }
        }
        Op::Kill(k) => {
            let signal = match k.signal.as_deref() {
                None | Some("HUP") => Signal::HUP,
                Some("TERM") => Signal::TERM,
                Some("KILL") => Signal::KILL,
                Some(s) => {
                    reply_err(&c.out, req, code::BAD_REQUEST, format!("signal {s:?} is not HUP, TERM or KILL"));
                    return Flow::Continue;
                }
            };
            if let Some(t) = by_id(srv, c, req, &k.id) {
                to_owner(c, &t, req, TermOp::Kill { signal, reply: true }).await;
                c.subs.remove(&t.handle);
            }
        }
        Op::Subscribe(s) => {
            if s.mode == Mode::Cells && c.proto < [1, 14] {
                reply_err(
                    &c.out,
                    req,
                    code::UNSUPPORTED,
                    format!(
                        "mode \"cells\" requires protocol 1.14 (client announced {}.{}); upgrade the client",
                        c.proto[0], c.proto[1]
                    ),
                );
                return Flow::Continue;
            }
            let last_created_at = s.last_created_at;
            let mode = s.mode;
            let Some(t) = srv.reg.by_id(&s.id) else {
                let msg = format!("no terminal {:?}", s.id);
                match srv.reg.lookup_ended(&s.id, last_created_at) {
                    Some(ended) => reply_wire_err(&c.out, req, WireError::no_terminal_ended(msg, ended)),
                    None => reply_err(&c.out, req, code::NO_TERMINAL, msg),
                }
                return Flow::Continue;
            };
            if c.subs.contains_key(&t.handle) {
                reply_err(&c.out, req, code::ALREADY_SUBSCRIBED, format!("already subscribed to {}", t.id));
            } else {
                let frame_acks = (mode == Mode::Cells).then(|| Arc::new(AtomicU32::new(0)));
                let (tx, rx) = oneshot::channel();
                let cmd = Cmd {
                    conn: c.id,
                    out: c.out.clone(),
                    req,
                    op: TermOp::Subscribe {
                        sub: Box::new(s),
                        client: c.client.clone(),
                        conn_suspended: c.conn_suspended,
                        frame_acks: frame_acks.clone(),
                    },
                    done: Some(tx),
                };
                if t.send(cmd).is_err() {
                    let msg = format!("terminal {} is gone", t.id);
                    match srv.reg.lookup_ended(&t.id, last_created_at) {
                        Some(ended) => reply_wire_err(&c.out, req, WireError::no_terminal_ended(msg, ended)),
                        None => reply_err(&c.out, req, code::NO_TERMINAL, msg),
                    }
                } else {
                    #[cfg(feature = "test-hooks")]
                    if srv.reg.cfg.test_hooks
                        && let Ok(p) = std::env::var("G3D_TERMD_TEST_SUBSCRIBE_QUEUED_FILE")
                        && std::path::Path::new(&p).exists()
                    {
                        use std::io::Write;
                        use std::os::unix::fs::OpenOptionsExt;
                        if let Ok(mut f) =
                            std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&p)
                        {
                            let _ = f.write_all(b"s\n");
                        }
                    }
                    match rx.await {
                        Ok(true) => {
                            c.subs.insert(t.handle, SubEntry { term: t, frame_acks });
                        }
                        Ok(false) => {}
                        Err(_) => {
                            let msg = format!("terminal {} failed while handling the request", t.id);
                            match srv.reg.lookup_ended(&t.id, last_created_at) {
                                Some(ended) => reply_wire_err(&c.out, req, WireError::no_terminal_ended(msg, ended)),
                                None => reply_err(&c.out, req, code::NO_TERMINAL, msg),
                            }
                        }
                    }
                }
            }
        }
        Op::Unsubscribe(h) => {
            if let Some(t) = subscribed(srv, c, req, h.handle).cloned() {
                to_owner(c, &t, req, TermOp::Unsubscribe).await;
                c.subs.remove(&h.handle);
                c.pasting.remove(&h.handle);
            }
        }
        Op::Take(tk) => {
            if let Some(t) = subscribed(srv, c, req, tk.handle).cloned() {
                to_owner(c, &t, req, TermOp::Take(Box::new(tk))).await;
            }
        }
        Op::Release(rl) => {
            if let Some(t) = subscribed(srv, c, req, rl.handle).cloned() {
                to_owner(c, &t, req, TermOp::Release { restore: rl.restore }).await;
            }
        }
        Op::Viewport(vp) => {
            if let Some(t) = subscribed(srv, c, req, vp.handle).cloned() {
                to_owner(c, &t, req, TermOp::Viewport { cols: vp.cols, rows: vp.rows }).await;
            }
        }
        Op::Sync(sy) => {
            if let Some(t) = subscribed(srv, c, req, sy.handle).cloned() {
                // Never await the owner here: a sync queued behind an open streaming paste must
                // not stall this connection's later requests or its socket EOF detection. The
                // owner thread queues it behind any in-flight paste chunk or held input from this
                // connection and writes the reply straight to `c.out`.
                if t.send(Cmd { conn: c.id, out: c.out.clone(), req, op: TermOp::Sync, done: None }).is_err() {
                    reply_err(&c.out, req, code::NO_TERMINAL, format!("terminal {} is gone", t.id));
                }
            }
        }
        Op::Suspend(sp) => match (sp.handle, sp.all) {
            (Some(h), None | Some(false)) => {
                if let Some(t) = subscribed(srv, c, req, h).cloned() {
                    to_owner(c, &t, req, TermOp::Suspend { suspended: sp.suspended }).await;
                }
            }
            (None, Some(true)) => {
                c.conn_suspended = sp.suspended;
                let mut handles: Vec<(u32, Arc<TermRef>)> = c.subs.iter().map(|(&h, e)| (h, e.term.clone())).collect();
                handles.sort_by_key(|(h, _)| *h);
                let mut waits = Vec::with_capacity(handles.len());
                let mut stale = Vec::new();
                for (h, t) in handles {
                    let (tx, rx) = oneshot::channel();
                    let cmd = Cmd {
                        conn: c.id,
                        out: c.out.clone(),
                        req: 0,
                        op: TermOp::SuspendConn { suspended: sp.suspended },
                        done: Some(tx),
                    };
                    if t.send(cmd).is_ok() {
                        waits.push(rx);
                    } else {
                        stale.push(h);
                    }
                }
                for h in stale {
                    c.subs.remove(&h);
                    c.pasting.remove(&h);
                }
                for rx in waits {
                    let _ = rx.await;
                }
                reply_ok(&c.out, req, &Empty {});
            }
            _ => {
                reply_err(&c.out, req, code::BAD_REQUEST, "suspend requires exactly one of handle or all: true");
            }
        },
        Op::SetPace(sp) => {
            if let Err(msg) = owner::validate_pace_hz(sp.hz) {
                reply_err(&c.out, req, code::BAD_REQUEST, msg);
                return Flow::Continue;
            }
            match (sp.handle, sp.all) {
                (Some(h), None | Some(false)) => {
                    if let Some(t) = subscribed(srv, c, req, h).cloned() {
                        to_owner(c, &t, req, TermOp::SetPace { hz: sp.hz }).await;
                    }
                }
                (None, Some(true)) => {
                    let mut handles: Vec<(u32, Arc<TermRef>)> =
                        c.subs.iter().map(|(&h, e)| (h, e.term.clone())).collect();
                    handles.sort_by_key(|(h, _)| *h);
                    let mut waits = Vec::with_capacity(handles.len());
                    let mut stale = Vec::new();
                    for (h, t) in handles {
                        let (tx, rx) = oneshot::channel();
                        let cmd = Cmd {
                            conn: c.id,
                            out: c.out.clone(),
                            req: 0,
                            op: TermOp::SetPaceConn { hz: sp.hz },
                            done: Some(tx),
                        };
                        if t.send(cmd).is_ok() {
                            waits.push(rx);
                        } else {
                            stale.push(h);
                        }
                    }
                    for h in stale {
                        c.subs.remove(&h);
                        c.pasting.remove(&h);
                    }
                    for rx in waits {
                        let _ = rx.await;
                    }
                    reply_ok(&c.out, req, &Empty {});
                }
                _ => {
                    reply_err(&c.out, req, code::BAD_REQUEST, "set_pace requires exactly one of handle or all: true");
                }
            }
        }
        Op::Resize(rz) => {
            if let Some(t) = subscribed(srv, c, req, rz.handle).cloned() {
                to_owner(c, &t, req, TermOp::Resize { cols: rz.cols, rows: rz.rows }).await;
            }
        }
        Op::Repaint(rp) => {
            if let Some(t) = subscribed(srv, c, req, rp.handle).cloned() {
                to_owner(c, &t, req, TermOp::Repaint { history_rows: rp.history_rows.unwrap_or(0) }).await;
            }
        }
        Op::View(vw) => {
            if vw.delta.is_none() && vw.live != Some(true) {
                reply_err(&c.out, req, code::BAD_REQUEST, "view needs delta or live: true");
                return Flow::Continue;
            }
            if let Some(t) = subscribed(srv, c, req, vw.handle).cloned() {
                to_owner(c, &t, req, TermOp::View { delta: vw.delta, live: vw.live == Some(true) }).await;
            }
        }
        Op::SetLabel(sl) => {
            let label = g3d_wire::sanitize_label(&sl.label);
            // Under the lock an upgrade starts under: a label the holder has once the upgrade's
            // `busy` begins is one the next brain is handed.
            let _g = srv.create_lock.lock().await;
            if srv.reg.upgrading.load(SeqCst) {
                reply_err(&c.out, req, code::BUSY, "termd is upgrading; set the label after it");
                return Flow::Continue;
            }
            if let Some(t) = by_id(srv, c, req, &sl.id) {
                srv.reg.set_label(&t, &label);
                reply_ok(&c.out, req, &SetLabelReply { id: t.id.clone(), label });
            }
        }
        Op::Env(q) => {
            if let Some(t) = by_id(srv, c, req, &q.id) {
                reply_ok(&c.out, req, &EnvReply { id: t.id.clone(), env: t.env.clone() });
            }
        }
        Op::Key(k) => {
            if let Some(t) = subscribed(srv, c, req, k.handle).cloned() {
                match crate::keys::spec(&k) {
                    Ok(spec) => {
                        to_owner(c, &t, req, TermOp::Key(Box::new(spec))).await;
                    }
                    Err((code, message)) => reply_err(&c.out, req, code, message),
                }
            }
        }
        Op::Mouse(m) => {
            if let Some(t) = subscribed(srv, c, req, m.handle).cloned() {
                match crate::mouse::spec(&m) {
                    Ok(spec) => {
                        to_owner(c, &t, req, TermOp::Mouse(Box::new(spec))).await;
                    }
                    Err((code, message)) => reply_err(&c.out, req, code, message),
                }
            }
        }
        Op::Paste(p) => {
            if let Some(t) = subscribed(srv, c, req, p.handle).cloned() {
                // A chunk's reply comes once its bytes are in the input buffer (the program reads
                // them): that is a paste's flow control. Other requests go on meanwhile; a client
                // that sends the next chunk before that reply waits here, its socket backing up.
                if let Some(prev) = c.pasting.remove(&p.handle) {
                    let _ = prev.await;
                }
                let op = TermOp::Paste {
                    text: p.text,
                    allow_unsafe: p.allow_unsafe == Some(true),
                    more: p.more == Some(true),
                };
                let (tx, rx) = oneshot::channel();
                if t.send(Cmd { conn: c.id, out: c.out.clone(), req, op, done: Some(tx) }).is_err() {
                    reply_err(&c.out, req, code::NO_TERMINAL, format!("terminal {} is gone", t.id));
                } else {
                    c.pasting.insert(p.handle, rx);
                }
            }
        }
        Op::Capture(cp) => {
            if let Some(t) = by_id(srv, c, req, &cp.id) {
                to_owner(c, &t, req, TermOp::Capture(cp)).await;
            }
        }
        Op::Stop => {
            let _ = srv.accepting.send(false);
            srv.stop_creating(|| true).await;
            crate::log(&format!("stop requested: killing {} terminal(s)", srv.reg.len()));
            owner::kill_all(&srv.reg).await;
            // The asker hears it as every other connection does, after its reply, and they hear
            // it now. Leaving from here, with this connection still among the server's, is what
            // keeps the process until the reply is in its socket (`end_namespace` waits for each
            // connection's writer): a fixed sleep once stood in for that, and held everyone's
            // word back by its 200 ms.
            reply_ok(&c.out, req, &Empty {});
            end_namespace(srv, exit_reason::STOP, "stop").await
        }
        Op::Upgrade(u) => {
            if let Some(b) = &u.binary {
                use std::os::unix::fs::PermissionsExt;
                let ok = std::fs::metadata(b).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
                if !ok {
                    reply_err(&c.out, req, code::BAD_REQUEST, format!("{b:?} is not an executable file"));
                    return Flow::Continue;
                }
            }
            let _g = srv.create_lock.lock().await;
            if srv.reg.upgrading.swap(true, SeqCst) {
                reply_err(&c.out, req, code::BUSY, "an upgrade is running");
                return Flow::Continue;
            }
            reply_ok(&c.out, req, &UpgradeReply { generation: srv.hold.welcome.generation });
            let (srv, out, holder) = (srv.clone(), c.out.clone(), u.holder == Some(true));
            tokio::spawn(async move { upgrade(srv, u.binary, holder, out).await });
        }
    }
    count_passive(srv, c);
    Flow::Continue
}

/// A connection that follows (the status document, the terminal set) and has asked for nothing
/// else is passive: it doesn't keep an empty namespace alive. Brings `Server::passive` up to date
/// with what `c` is now.
fn count_passive(srv: &Server, c: &mut Conn) {
    let passive = !c.active && (srv.hub.follows(c.id) || srv.reg.feed.follows(c.id));
    if passive != c.passive {
        c.passive = passive;
        if passive {
            srv.passive.fetch_add(1, SeqCst);
        } else {
            srv.passive.fetch_sub(1, SeqCst);
        }
    }
}

/// Sends every terminal's owner thread one op and waits for each answer.
async fn to_all(reg: &Registry, op: impl Fn() -> TermOp) -> Vec<(String, bool)> {
    let mut waits = Vec::new();
    for t in reg.all() {
        let (tx, rx) = oneshot::channel();
        let cmd = Cmd { conn: 0, out: ConnOut::new(), req: 0, op: op(), done: Some(tx) };
        if t.send(cmd).is_ok() {
            waits.push((t.id.clone(), rx));
        }
    }
    let mut out = Vec::new();
    for (id, rx) in waits {
        out.push((id, rx.await.unwrap_or(false)));
    }
    out
}

/// `upgrade` (DESIGN.md, "Screens after an upgrade"): the holder starts the candidate; this brain
/// stops accepting, cuts every terminal between reads into a handoff blob, and waits. On
/// `commit` it closes every connection with `ERROR restart` and exits; the candidate continues
/// each terminal at exactly its cut. On failure everything resumes and the asker hears why.
/// With `holder`, the holder re-execs into the new binary at the commit (`g3d upgrade --holder`)
/// and starts a brain of it from the handoff; to this brain it is the same handoff.
async fn upgrade(srv: Arc<Server>, binary: Option<String>, holder: bool, asker: Arc<ConnOut>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    *srv.upgrade_tx.lock().unwrap() = Some(tx);
    let mut msg = json!({"m": "upgrade"});
    if let Some(b) = &binary {
        msg["binary"] = json!(b);
    }
    if holder {
        msg["holder"] = json!(true);
    }
    crate::log(&format!(
        "upgrade{} requested ({})",
        if holder { " of the holder" } else { "" },
        binary.as_deref().unwrap_or("the holder's binary")
    ));
    srv.hold.send(&msg, &[]);
    let wait = srv.upgrade_deadline + Duration::from_secs(5);
    let Some(m) = next(&mut rx, wait).await else {
        srv.hold.send(&json!({"m": "upgrade_cancel", "why": "no candidate in time"}), &[]);
        return upgrade_failed(&srv, &asker, "the holder started no candidate in time".into()).await;
    };
    if g3d_hold::link::name(&m) != "candidate" {
        let why = m.get("why").and_then(Value::as_str).unwrap_or("?").to_owned();
        return upgrade_failed(&srv, &asker, why).await;
    }
    let engine = m.get("engine").and_then(Value::as_str).unwrap_or("").to_owned();
    let same = engine == srv.reg.cfg.engine;
    crate::log(&format!(
        "upgrade: candidate pid {} ({engine}); handing over {} terminal(s) as {}",
        m.get("pid").and_then(Value::as_u64).unwrap_or(0),
        srv.reg.len(),
        if same { "snapshots" } else { "VT repaints (another engine)" }
    ));
    let _ = srv.accepting.send(false);
    let cut = to_all(&srv.reg, || TermOp::Cut { snapshot: same }).await;
    let bad: Vec<String> = cut.into_iter().filter(|(_, ok)| !ok).map(|(id, _)| id).collect();
    if !bad.is_empty() {
        let why = format!("could not hand over {}", bad.join(", "));
        srv.hold.send(&json!({"m": "upgrade_cancel", "why": why}), &[]);
        return upgrade_failed(&srv, &asker, why).await;
    }
    srv.hold.send(&json!({"m": "handoff_done"}), &[]);
    let Some(m) = next(&mut rx, wait).await else {
        srv.hold.send(&json!({"m": "upgrade_cancel", "why": "no commit in time"}), &[]);
        return upgrade_failed(&srv, &asker, "the candidate was not ready in time".into()).await;
    };
    if g3d_hold::link::name(&m) != "commit" {
        let why = m.get("why").and_then(Value::as_str).unwrap_or("?").to_owned();
        return upgrade_failed(&srv, &asker, why).await;
    }
    srv.committing.store(true, SeqCst);
    let outs = srv.snapshot_outs();
    crate::log(&format!("upgrade: handed over; closing {} connection(s) with ERROR restart", outs.len()));
    let restart = frame::encode_json(
        ty::ERROR,
        0,
        &WireError::new(code::RESTART, "termd's engine is being replaced; reconnect now"),
    );
    for (_, _, o) in &outs {
        o.frame_and_close_after_drain(restart.clone());
    }
    drain_outs(&outs, "upgrade").await;
    #[cfg(feature = "test-hooks")]
    test_commit_hold().await;
    std::process::exit(0);
}

/// Test hook (armed only under `test-hooks` + `G3D_TERMD_TEST_HOOKS=1`): holds the committing
/// brain before exit until a byte (or EOF) arrives on `G3D_TERMD_TEST_COMMIT_HOLD_FILE` (a FIFO),
/// optionally writing `"commit\n"` to `G3D_TERMD_TEST_COMMIT_ENTERED_FILE` first so tests wake
/// event-driven without sleeps or log polling.
#[cfg(feature = "test-hooks")]
async fn test_commit_hold() {
    if !crate::test_hooks_armed() {
        return;
    }
    let Ok(hold_path) = std::env::var("G3D_TERMD_TEST_COMMIT_HOLD_FILE") else {
        return;
    };
    if !std::path::Path::new(&hold_path).exists() {
        return;
    }
    let entered_path = std::env::var("G3D_TERMD_TEST_COMMIT_ENTERED_FILE").ok();
    crate::log(&format!("test hook: {hold_path} exists; holding commit before exit"));
    let _ = tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        if let Some(ep) = entered_path
            && std::path::Path::new(&ep).exists()
            && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&ep)
        {
            let _ = f.write_all(b"commit\n");
        }
        if let Ok(mut f) = std::fs::File::open(&hold_path) {
            let mut b = [0u8; 1];
            let _ = f.read(&mut b);
        }
    })
    .await;
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Value>, wait: Duration) -> Option<Value> {
    tokio::time::timeout(wait, rx.recv()).await.ok().flatten()
}

/// The upgrade didn't happen: every terminal reads again, connections are accepted again, and
/// the asker hears why on stream 0.
async fn upgrade_failed(srv: &Arc<Server>, asker: &Arc<ConnOut>, why: String) {
    *srv.upgrade_tx.lock().unwrap() = None;
    to_all(&srv.reg, || TermOp::Resume).await;
    let _ = srv.accepting.send(true);
    srv.reg.upgrading.store(false, SeqCst);
    crate::log(&format!("upgrade failed: {why}; carrying on"));
    srv.hub.errors.record(
        "upgrade_failed",
        None,
        format!("an upgrade did not happen: {why}; the running engine carries on"),
    );
    asker.frame(frame::encode_json(ty::EVENT, 0, &Event::UpgradeFailed { message: why }));
}

/// Routes one holder message (`exited` / `snapshot_kept` / `snapshot_lost`) to its owner thread.
/// On hold 2.4+ (`id` and `created_at > 0` present), the holder's reap is always recorded in the
/// close ring (overwriting any brain `finish(None)` placeholder) in addition to notifying the live
/// owner thread, so the authoritative holder entry wins in every interleaving — including if
/// `t.send` lands after `Owner::finish`'s final `try_recv` drain and before `rx` is dropped.
fn route_hold_told(reg: &Registry, h: u32, told: Told) {
    match told {
        Told::Exited { exit, id, created_at } => {
            if let (Some(id), Some(created_at)) = (id, created_at)
                && created_at > 0
            {
                let at_ms = exit.at_ms.unwrap_or_else(status::ms_now);
                let exit_status = (exit.code.is_some() || exit.signal.is_some())
                    .then(|| ExitStatus { code: exit.code, signal: exit.signal.map(crate::spawn::signal_name) });
                reg.record_ended(id, created_at, EndedInfo { at_ms, exit: exit_status });
            }
            if let Some(t) = reg.by_handle(h) {
                let _ = t.send(Cmd { conn: 0, out: ConnOut::new(), req: 0, op: TermOp::Exited(exit), done: None });
            }
        }
        Told::Saved { seq, kept } => {
            if let Some(t) = reg.by_handle(h) {
                let _ =
                    t.send(Cmd { conn: 0, out: ConnOut::new(), req: 0, op: TermOp::Saved { seq, kept }, done: None });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConnOut, wait_flushed_or_stalled_for};
    use g3d_wire::{is_disallowed_client_char, sanitize_client};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixStream;

    #[test]
    fn sanitize_client_strips_controls_bidi_format_and_clips_on_char_boundary() {
        assert_eq!(sanitize_client("example-client/1.0"), "example-client/1.0");
        // C0, DEL, C1, CGJ (U+034F), line/paragraph separators, bidi overrides/isolates/marks, format chars.
        let dirty = "a\x00b\tc\nd\re\x1bf\x7fg\u{80}h\u{9b}i\u{00ad}j\u{034f}k\u{061c}l\u{200b}m\u{200e}n\u{200f}o\u{2028}p\u{2029}q\u{202a}r\u{202e}s\u{2066}t\u{2069}u\u{feff}v\u{e0001}w";
        assert_eq!(sanitize_client(dirty), "abcdefghijklmnopqrstuvw");
        assert!(is_disallowed_client_char('\u{034f}'));

        // 4-byte UTF-8 char straddling the 128-byte boundary (126 + 4 = 130 > 128 -> 126).
        let mut s126 = "a".repeat(126);
        s126.push('🦀');
        s126.push('z');
        let out126 = sanitize_client(&s126);
        assert_eq!(out126.len(), 126);
        assert_eq!(out126, "a".repeat(126));

        // 4-byte UTF-8 char fitting cleanly at 128 bytes (124 + 4 = 128).
        let mut s124 = "a".repeat(124);
        s124.push('🦀');
        s124.push('z');
        let out124 = sanitize_client(&s124);
        assert_eq!(out124.len(), 128);
        assert!(out124.ends_with('🦀'));

        // Stripped bidi/control bytes do not count toward the 128-byte budget.
        let mut with_bidi = "\u{202e}\x1b[31m".to_string();
        with_bidi.push_str(&"x".repeat(120));
        with_bidi.push('\u{2066}');
        with_bidi.push_str("tail");
        let out = sanitize_client(&with_bidi);
        assert_eq!(out.len(), 128);
        assert_eq!(out, format!("[31m{}tail", "x".repeat(120)));
    }

    #[tokio::test]
    async fn flush_persists_when_writer_finishes_with_no_receivers() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (_rd, wr) = server.into_split();
        let out = ConnOut::new();
        // Writer finishes completely before any receiver subscribes to `flushed`.
        out.frame_and_close_after_drain(b"stop-reply".to_vec());
        out.run_writer(wr).await;
        assert!(out.written_out(), "written_out must persist even with zero watch receivers");
        assert!(
            wait_flushed_or_stalled_for(&out, Duration::from_millis(50)).await,
            "wait_flushed_or_stalled must return true immediately without hitting the stall cap"
        );
        out.wait_flushed().await;
        let mut got = Vec::new();
        peer.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"stop-reply");
    }

    #[tokio::test]
    async fn wait_flushed_completes_immediately_for_idle_unread_peer() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (_rd, wr) = server.into_split();
        let out = ConnOut::new();
        let writer = {
            let out = out.clone();
            tokio::spawn(async move { out.run_writer(wr).await })
        };
        let t0 = Instant::now();
        out.frame_and_close_after_drain(b"final-frame".to_vec());
        // Peer has NOT read or closed yet; flush still finishes immediately into its socket buffer.
        assert!(wait_flushed_or_stalled_for(&out, Duration::from_secs(1)).await);
        assert!(t0.elapsed() < Duration::from_millis(200));
        writer.await.unwrap();
        let mut got = Vec::new();
        peer.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"final-frame");
    }

    #[tokio::test]
    async fn wait_flushed_reports_stall_when_socket_buffer_stops_draining() {
        let (server, _stuck_peer) = tokio::io::duplex(64);
        let out = ConnOut::new();
        let _writer = {
            let out = out.clone();
            tokio::spawn(async move { out.run_writer(server).await })
        };
        out.frame_and_close_after_drain(vec![b'x'; 256]);
        let cap = Duration::from_millis(60);
        let t0 = Instant::now();
        assert!(!wait_flushed_or_stalled_for(&out, cap).await);
        assert!(t0.elapsed() >= cap);
        assert!(!out.written_out());
    }

    #[tokio::test]
    async fn wait_flushed_restarts_stall_bound_while_bytes_keep_moving() {
        let (server, mut slow_peer) = tokio::io::duplex(64);
        let out = ConnOut::new();
        let writer = {
            let out = out.clone();
            tokio::spawn(async move { out.run_writer(server).await })
        };
        // 512 bytes over a 64-byte pipe, read 64 bytes every 25 ms (~200 ms total > 80 ms cap).
        let payload = vec![b'y'; 512];
        out.frame_and_close_after_drain(payload.clone());
        let reader = tokio::spawn(async move {
            let mut got = Vec::new();
            let mut chunk = [0u8; 64];
            loop {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let n = slow_peer.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&chunk[..n]);
            }
            got
        });
        assert!(wait_flushed_or_stalled_for(&out, Duration::from_millis(120)).await);
        writer.await.unwrap();
        assert_eq!(reader.await.unwrap(), payload);
    }

    /// (L5 + L7 + N2) The authoritative holder `exited` entry wins over a brain `finish(None)`
    /// placeholder in BOTH orders — even when the handle is still in `Registry` with an open `rx`
    /// that already finished its `try_recv` drain — and `Registry::new` clamps `ended_ring` to
    /// `ENDED_RING_MAX`.
    #[test]
    fn late_holder_exited_overwrites_brain_placeholder_and_clamps_ended_ring() {
        use super::{EndedInfo, ExitStatus, Registry, TermRef, Told, route_hold_told};
        use crate::hold;

        let reg = Registry::for_test(g3d_hold::ENDED_RING_MAX + 12_345);
        assert_eq!(reg.cfg.ended_ring, g3d_hold::ENDED_RING_MAX);

        // Order A1: `finish(None)` recorded placeholder and left `Registry`, then holder `exited` arrives.
        reg.record_ended_if_absent("t1".into(), 100, EndedInfo { at_ms: 500, exit: None });
        assert_eq!(reg.lookup_ended("t1", Some(100)), Some(EndedInfo { at_ms: 500, exit: None }));
        route_hold_told(
            &reg,
            1,
            Told::Exited {
                exit: hold::Exit { code: Some(9), signal: None, at_ms: Some(750) },
                id: Some("t1".into()),
                created_at: Some(100),
            },
        );
        assert_eq!(
            reg.lookup_ended("t1", Some(100)),
            Some(EndedInfo { at_ms: 750, exit: Some(ExitStatus { code: Some(9), signal: None }) })
        );

        // Order A2 (N2 race): `finish(None)` recorded placeholder, handle is still in `Registry`
        // and `rx` is still open (after final `try_recv`, before drop), so `t.send` succeeds —
        // `route_hold_told` must STILL overwrite the placeholder immediately.
        let (tref2, _rx2_unpolled) = TermRef::for_test_with_rx("t2", 2);
        reg.insert_for_test(tref2);
        reg.record_ended_if_absent("t2".into(), 200, EndedInfo { at_ms: 600, exit: None });
        route_hold_told(
            &reg,
            2,
            Told::Exited {
                exit: hold::Exit { code: None, signal: Some(libc::SIGKILL), at_ms: Some(850) },
                id: Some("t2".into()),
                created_at: Some(200),
            },
        );
        assert_eq!(
            reg.lookup_ended("t2", Some(200)),
            Some(EndedInfo { at_ms: 850, exit: Some(ExitStatus { code: None, signal: Some("KILL".into()) }) })
        );

        // Order B: holder `exited` arrives via `route_hold_told` FIRST, then `finish(None)` runs
        // `record_ended_if_absent` — the placeholder must NOT overwrite the authoritative entry.
        let (tref3, _rx3) = TermRef::for_test_with_rx("t3", 3);
        reg.insert_for_test(tref3);
        route_hold_told(
            &reg,
            3,
            Told::Exited {
                exit: hold::Exit { code: Some(42), signal: None, at_ms: Some(900) },
                id: Some("t3".into()),
                created_at: Some(300),
            },
        );
        reg.record_ended_if_absent("t3".into(), 300, EndedInfo { at_ms: 999, exit: None });
        assert_eq!(
            reg.lookup_ended("t3", Some(300)),
            Some(EndedInfo { at_ms: 900, exit: Some(ExitStatus { code: Some(42), signal: None }) })
        );
    }
}
