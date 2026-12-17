//! The brain's side of the hold link (DESIGN.md, "Holder and brain"): the startup handshake that
//! hands this brain the listening socket, the `seq_marks` page and every terminal, then a reader
//! thread that routes the holder's messages, and the requests the brain sends it.

use g3d_hold::link::{self, Fill, Msg, Reader};
use rustix::fd::{AsFd, FromRawFd, OwnedFd};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// What the holder said at `welcome`.
pub struct Welcome {
    pub instance: String,
    pub generation: u64,
    pub holder_pid: u32,
    pub holder_version: String,
    pub candidate: bool,
    pub max_terminals: usize,
    /// The holder's hold protocol version.
    pub hold: [u64; 2],
    /// When the holder started (ms since the epoch): the namespace's age.
    pub started_at: u64,
    /// (hold 2.1) Brains replaced so far, by cause; zero from an older holder.
    pub restarts: g3d_wire::BrainRestarts,
    /// (hold 2.1) Why this brain starts (`first`, `crash`, `watchdog`, `upgrade`), when, and how
    /// the last one ended; `unknown` from an older holder.
    pub reason: String,
    pub at: u64,
    /// When the namespace's brain was last failed before this one (epoch ms).
    pub failed_at: Option<u64>,
    pub exit: Option<g3d_wire::ExitStatus>,
    /// (hold 2.2) How the namespace knows each terminal's processes.
    pub trees: g3d_hold::tree::Trees,
    /// (hold 2.2) What ended terminals left running.
    pub leftovers: Vec<Leftover>,
    /// (hold 2.2) Times the holder has re-exec'd, and why its last re-exec failed if it did.
    pub upgrades: u64,
    pub upgrade_failed: Option<String>,
    /// (hold 2.4) Bounded recent-close ring seeded from the holder (empty from an older holder).
    pub ended: Vec<Ended>,
}

/// (hold 2.4) One recently ended terminal seeded from `welcome.ended`.
#[derive(Clone, Debug)]
pub struct Ended {
    pub id: String,
    pub created_at: u64,
    pub at_ms: u64,
    pub exit: Option<g3d_wire::ExitStatus>,
}

impl Ended {
    pub fn from_msg(m: &Value) -> Option<Self> {
        let id = m.get("id")?.as_str()?.to_owned();
        let created_at = m.get("created_at")?.as_u64()?;
        let at_ms = m.get("at_ms")?.as_u64()?;
        let exit = m.get("exit").and_then(|v| {
            if v.is_null() {
                return None;
            }
            let e = Exit::from_msg(v);
            (e.code.is_some() || e.signal.is_some())
                .then(|| g3d_wire::ExitStatus { code: e.code, signal: e.signal.map(crate::spawn::signal_name) })
        });
        Some(Ended { id, created_at, at_ms, exit })
    }
}

/// What a terminal whose program ended left running, as the holder reports it (`leftover`).
#[derive(Clone, Debug)]
pub struct Leftover {
    pub handle: u32,
    pub id: String,
    pub pid: u32,
    pub tree: g3d_hold::tree::Tree,
    pub since: u64,
}

impl Leftover {
    pub fn from_msg(m: &Value) -> Option<Self> {
        Some(Leftover {
            handle: m.get("handle")?.as_u64()? as u32,
            id: m.get("id")?.as_str()?.to_owned(),
            pid: m.get("pid")?.as_u64()? as u32,
            tree: g3d_hold::tree::Tree::from_json(m.get("tree")?)?,
            since: m.get("since").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// One terminal the holder keeps, as it handed it to this brain.
pub struct Held {
    pub handle: u32,
    pub slot: u32,
    pub id: String,
    pub pid: u32,
    pub meta: Value,
    pub exit: Option<Exit>,
    pub master: OwnedFd,
    /// Newest first.
    pub blobs: Vec<OwnedFd>,
}

/// How a program ended, as the holder reaped it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// (hold 2.4) Epoch ms when the holder reaped the program, if reported.
    pub at_ms: Option<u64>,
}

impl Exit {
    pub fn from_msg(m: &Value) -> Self {
        Exit {
            code: m.get("code").and_then(Value::as_i64).map(|c| c as i32),
            signal: m.get("signal").and_then(Value::as_i64).map(|s| s as i32),
            at_ms: m.get("at_ms").and_then(Value::as_u64),
        }
    }
}

/// What the holder says of one terminal, for its owner thread.
#[derive(Clone, Debug)]
pub enum Told {
    /// It reaped the program. On hold 2.4+, carries `(id, created_at)` so the brain can overwrite
    /// any placeholder `finish(None)` close-ring entry even after the owner thread has exited.
    Exited { exit: Exit, id: Option<String>, created_at: Option<u64> },
    /// (hold 2.3) What became of the screen sent to be saved at `seq`: kept, or lost because the
    /// holder had no descriptor for it.
    Saved { seq: u64, kept: bool },
}

impl Told {
    pub fn exited_from_msg(m: &Value) -> Self {
        Told::Exited {
            exit: Exit::from_msg(m),
            id: m.get("id").and_then(Value::as_str).map(str::to_owned),
            created_at: m.get("created_at").and_then(Value::as_u64),
        }
    }
}

/// Messages the server acts on: `candidate`, `upgrade_abort`, `commit`, `shutdown`.
pub type Ctl = mpsc::UnboundedReceiver<Value>;

pub struct Hold {
    sock: OwnedFd,
    wmu: Mutex<()>,
    next_req: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Msg>>>,
    pub welcome: Welcome,
}

/// The `seq_marks` page, mapped: each terminal's `seq` after the brain's latest read, at its slot.
pub struct Marks {
    base: *const AtomicU64,
    n: usize,
}

// SAFETY: the page is shared memory of AtomicU64s, mapped for the process's life.
unsafe impl Send for Marks {}
unsafe impl Sync for Marks {}

impl Marks {
    fn map(fd: &OwnedFd, n: usize) -> std::io::Result<Self> {
        let p = g3d_hold::shm::map(fd, n * g3d_hold::MARK_BYTES, true)?;
        Ok(Marks { base: p as *const AtomicU64, n })
    }

    pub fn get(&self, slot: u32) -> u64 {
        assert!((slot as usize) < self.n);
        // SAFETY: in bounds of a mapping that lives as long as the process.
        u64::from_le(unsafe { &*self.base.add(slot as usize) }.load(Ordering::Relaxed))
    }

    pub fn set(&self, slot: u32, seq: u64) {
        assert!((slot as usize) < self.n);
        // SAFETY: as above.
        unsafe { &*self.base.add(slot as usize) }.store(seq.to_le(), Ordering::Relaxed);
    }
}

/// Everything the startup handshake hands over.
pub struct Start {
    pub hold: Arc<Hold>,
    pub listener: OwnedFd,
    pub marks: Arc<Marks>,
    pub terms: Vec<Held>,
    pub ctl: Ctl,
    reader: Reader,
    ctl_tx: mpsc::UnboundedSender<Value>,
    /// `exited` messages received before `terms_done` for handles not in `terms` (e.g., a
    /// terminal killed under the old brain that exited during `Stage::Cutting`), replayed through
    /// `wait_go`'s `exited` callback so the new brain's close ring stays current.
    early_exited: Vec<(u32, Told)>,
}

/// What the brain does when the holder is gone, before it exits (`on_holder_gone`).
static HOLDER_GONE: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Sets what runs when the holder closes the link (its death): the trees' end.
pub fn on_holder_gone(f: Box<dyn Fn() + Send + Sync>) {
    let _ = HOLDER_GONE.set(f);
}

fn fail(msg: impl std::fmt::Display) -> ! {
    crate::log(&format!("hold link: {msg}; exiting"));
    std::process::exit(1);
}

/// The holder closed the link: it is gone, and every shell's parent with it.
fn holder_gone() -> ! {
    crate::log("hold link: the holder closed the link; exiting");
    if let Some(f) = HOLDER_GONE.get() {
        f();
    }
    std::process::exit(1);
}

/// This process's open-file limit, for a message about running into it.
fn nofile() -> u64 {
    g3d_hold::open_file_limit()
}

/// Blocks until the next message.
fn recv(sock: &OwnedFd, rd: &mut Reader) -> Msg {
    loop {
        match rd.next_msg() {
            Ok(Some(m)) => return m,
            Ok(None) => {}
            Err(e) => fail(e),
        }
        match rd.fill(sock.as_fd()) {
            Ok(Fill::Data) | Ok(Fill::Empty) => {}
            Ok(Fill::Eof) => holder_gone(),
            Err(e) => fail(e),
        }
    }
}

/// Says hello on the inherited link and takes what the holder hands a new brain: `welcome`
/// (listener, `seq_marks`), each `term`, `terms_done`.
pub fn start(fd: i32, engine: &str) -> Start {
    // SAFETY: the holder passed this fd number on the command line; nothing else owns it.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let _ = rustix::io::fcntl_setfd(&sock, rustix::io::FdFlags::CLOEXEC);
    let hello = json!({"m": "hello", "hold": g3d_hold::HOLD, "engine": engine,
        "version": crate::VERSION, "pid": std::process::id()});
    if let Err(e) = link::send_blocking(sock.as_fd(), &hello, &[]) {
        fail(e);
    }
    let mut rd = Reader::default();
    // What the holder hands a starting brain can't be done without: a brain with no room for it
    // in its descriptor table says so and leaves, and the holder's count of failed starts and
    // its `brain_failed` take it from there.
    let whole = |m: Msg| {
        if m.lost_fds {
            fail(format!(
                "no descriptor left for what the holder hands a brain with {:?} (open files: limit {})",
                link::name(&m.body),
                nofile()
            ));
        }
        (m.body, m.fds)
    };
    let (w, fds) = whole(recv(&sock, &mut rd));
    if link::name(&w) != "welcome" || fds.len() != 2 {
        fail(format!("expected welcome with 2 fds, got {:?} with {}", link::name(&w), fds.len()));
    }
    let s = |k: &str| w.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let n = |k: &str| w.get(k).and_then(Value::as_u64).unwrap_or(0);
    let welcome = Welcome {
        instance: s("instance"),
        generation: n("generation"),
        holder_pid: n("holder_pid") as u32,
        holder_version: s("holder_version"),
        candidate: w.get("candidate").and_then(Value::as_bool).unwrap_or(false),
        max_terminals: n("max_terminals") as usize,
        hold: w.get("hold").and_then(|h| serde_json::from_value(h.clone()).ok()).unwrap_or([0, 0]),
        started_at: n("started_at"),
        restarts: w.get("restarts").and_then(|r| serde_json::from_value(r.clone()).ok()).unwrap_or_default(),
        reason: w.pointer("/last_start/reason").and_then(Value::as_str).unwrap_or("unknown").to_owned(),
        at: w.pointer("/last_start/at").and_then(Value::as_u64).unwrap_or(0),
        failed_at: w.pointer("/last_start/failed_at").and_then(Value::as_u64),
        exit: w.pointer("/last_start/exit").map(|e| {
            let e = Exit::from_msg(e);
            g3d_wire::ExitStatus { code: e.code, signal: e.signal.map(crate::spawn::signal_name) }
        }),
        trees: w.get("trees").and_then(g3d_hold::tree::Trees::from_json).unwrap_or_else(|| {
            g3d_hold::tree::Trees::Session { why: "the holder predates process trees (hold 2.2)".into() }
        }),
        upgrades: n("upgrades"),
        upgrade_failed: w.get("upgrade_failed").and_then(Value::as_str).map(str::to_owned),
        leftovers: w
            .get("leftovers")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Leftover::from_msg).collect())
            .unwrap_or_default(),
        ended: w
            .get("ended")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Ended::from_msg).collect())
            .unwrap_or_default(),
    };
    let mut fds = fds.into_iter();
    let listener = fds.next().expect("listener");
    let marks = Marks::map(&fds.next().expect("marks"), welcome.max_terminals)
        .unwrap_or_else(|e| fail(format!("seq_marks: {e}")));
    let mut terms = Vec::new();
    let mut early_exited = Vec::new();
    loop {
        let (m, fds) = whole(recv(&sock, &mut rd));
        match link::name(&m) {
            "term" => {
                let mut fds = fds.into_iter();
                let Some(master) = fds.next() else { fail("a term without its master fd") };
                let u = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
                let ended_at = m.get("ended_at").and_then(Value::as_u64);
                let exit = m.get("exit").map(|e| {
                    let mut ex = Exit::from_msg(e);
                    if ex.at_ms.is_none() {
                        ex.at_ms = ended_at;
                    }
                    ex
                });
                terms.push(Held {
                    handle: u("handle") as u32,
                    slot: u("slot") as u32,
                    id: m.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                    pid: u("pid") as u32,
                    meta: m.get("meta").cloned().unwrap_or(Value::Null),
                    exit,
                    master,
                    blobs: fds.collect(),
                });
            }
            "terms_done" => break,
            "exited" => {
                let h = m.get("handle").and_then(Value::as_u64).unwrap_or(0) as u32;
                if let Some(t) = terms.iter_mut().find(|t| t.handle == h) {
                    t.exit = Some(Exit::from_msg(&m));
                } else {
                    early_exited.push((h, Told::exited_from_msg(&m)));
                }
            }
            other => crate::log(&format!("hold link: {other:?} before terms_done; ignored")),
        }
    }
    // Prune any pre-`terms_done` `exited` whose `term` arrived later in the same handoff (its
    // exit status is already carried on `Held`).
    early_exited.retain(|(h, _)| !terms.iter().any(|t| t.handle == *h));
    let (ctl_tx, ctl) = mpsc::unbounded_channel();
    let hold = Arc::new(Hold {
        sock,
        wmu: Mutex::new(()),
        next_req: AtomicU64::new(1),
        pending: Mutex::new(HashMap::new()),
        welcome,
    });
    Start { hold, listener, marks: Arc::new(marks), terms, ctl, reader: rd, ctl_tx, early_exited }
}

impl Start {
    /// Waits for `go` (the holder's word that no other brain reads the PTYs any more), replaying
    /// any pre-`terms_done` `exited` messages for unknown handles and passing live `exited`
    /// messages through `exited`, then starts the reader thread.
    pub fn wait_go(&mut self, exited: &dyn Fn(u32, Told)) {
        for (h, told) in self.early_exited.drain(..) {
            exited(h, told);
        }
        loop {
            let m = recv(&self.hold.sock, &mut self.reader).body;
            match link::name(&m) {
                "go" => break,
                "exited" => {
                    exited(m.get("handle").and_then(Value::as_u64).unwrap_or(0) as u32, Told::exited_from_msg(&m))
                }
                "shutdown" => {
                    crate::log("the holder is ending the namespace before this brain started; exiting");
                    std::process::exit(0);
                }
                other => crate::log(&format!("hold link: {other:?} before go; ignored")),
            }
        }
    }

    /// Starts the thread that routes the holder's messages for the brain's life.
    pub fn spawn_reader(self, told: Box<dyn Fn(u32, Told) + Send>) -> (Arc<Hold>, Ctl) {
        let Start { hold, ctl, mut reader, ctl_tx, .. } = self;
        let h = hold.clone();
        std::thread::Builder::new()
            .name("hold-link".into())
            .spawn(move || {
                loop {
                    let msg = recv(&h.sock, &mut reader);
                    let m = &msg.body;
                    match link::name(m) {
                        "spawned" => {
                            let req = m.get("req").and_then(Value::as_u64).unwrap_or(0);
                            if let Some(tx) = h.pending.lock().unwrap().remove(&req) {
                                let _ = tx.send(msg);
                            }
                        }
                        "exited" => {
                            told(m.get("handle").and_then(Value::as_u64).unwrap_or(0) as u32, Told::exited_from_msg(m))
                        }
                        name @ ("snapshot_kept" | "snapshot_lost") => told(
                            m.get("handle").and_then(Value::as_u64).unwrap_or(0) as u32,
                            Told::Saved {
                                seq: m.get("seq").and_then(Value::as_u64).unwrap_or(0),
                                kept: name == "snapshot_kept",
                            },
                        ),
                        _ => {
                            let _ = ctl_tx.send(msg.body);
                        }
                    }
                }
            })
            .expect("hold-link thread");
        (hold, ctl)
    }
}

impl Hold {
    /// Whether this holder says what became of each screen sent to it to save (hold 2.3:
    /// `snapshot_kept`, `snapshot_lost`). An older one says nothing, and a screen sent is taken
    /// as saved.
    pub fn confirms_saves(&self) -> bool {
        self.welcome.hold >= [2, 3]
    }

    /// Whether this holder keeps what the brain changes in a terminal's meta after `spawn` (hold
    /// 2.5 `meta`: its label). An older one would log the message as unexpected and drop it.
    pub fn keeps_meta(&self) -> bool {
        self.welcome.hold >= [2, 5]
    }

    /// Sends a message. A failed send means the holder is gone, and with it every shell: the
    /// brain has nothing left to serve.
    pub fn send(&self, msg: &Value, fds: &[OwnedFd]) {
        let _g = self.wmu.lock().unwrap();
        if let Err(e) = link::send_blocking(self.sock.as_fd(), msg, &link::borrow(fds)) {
            crate::log(&format!("hold link: send {:?}: {e}", link::name(msg)));
            holder_gone();
        }
    }

    /// Asks the holder to start a program; answers with `(handle, slot, pid, master)`.
    pub async fn spawn(&self, mut req: Value) -> Result<(u32, u32, u32, OwnedFd), String> {
        let n = self.next_req.fetch_add(1, Ordering::SeqCst);
        req["m"] = json!("spawn");
        req["req"] = json!(n);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(n, tx);
        self.send(&req, &[]);
        let Msg { body: m, fds, lost_fds } = rx.await.map_err(|_| "the holder did not answer".to_owned())?;
        if let Some(e) = m.get("error").and_then(Value::as_str) {
            return Err(e.to_owned());
        }
        let u = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
        let Some(master) = fds.into_iter().next() else {
            // The holder started the program and holds it, and this brain has no PTY to serve it
            // through: it ends here, before anyone was told of a terminal.
            self.unowned(&m);
            return Err(if lost_fds {
                format!(
                    "termd's engine has no descriptor left for the terminal's PTY (open files: limit {}); \
                     its program was hung up",
                    nofile()
                )
            } else {
                "the holder sent no PTY; its program was hung up".to_owned()
            });
        };
        Ok((u("handle"), u("slot"), u("pid"), master))
    }

    /// Ends the program of a `spawned` that came without its PTY: hung up, and the holder's hold
    /// on it released. Left held it would run on in no list and come back as a terminal nobody
    /// created at the next brain's start.
    fn unowned(&self, spawned: &Value) {
        let Some(handle) = spawned.get("handle").and_then(Value::as_u64) else { return };
        crate::log(&format!("terminal handle {handle}: its PTY did not arrive; hanging up its program"));
        self.send(&json!({"m": "kill", "handle": handle, "signal": libc::SIGHUP}), &[]);
        self.send(&json!({"m": "release", "handle": handle}), &[]);
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> (Arc<Self>, Arc<Marks>) {
        let (sock, _peer) = g3d_hold::pipe(true).expect("pipe");
        let shm = g3d_hold::shm::create("test-marks", 8 * g3d_hold::MARK_BYTES).expect("shm");
        let marks = Arc::new(Marks::map(&shm, 8).expect("map marks"));
        let hold = Arc::new(Hold {
            sock,
            wmu: Mutex::new(()),
            next_req: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            welcome: Welcome {
                instance: "test-inst".into(),
                generation: 1,
                holder_pid: 1,
                holder_version: "test".into(),
                candidate: false,
                max_terminals: 8,
                hold: g3d_hold::HOLD,
                started_at: 1,
                restarts: g3d_wire::BrainRestarts::default(),
                reason: "first".into(),
                at: 1,
                failed_at: None,
                exit: None,
                trees: g3d_hold::tree::Trees::Session { why: "test".into() },
                leftovers: Vec::new(),
                upgrades: 0,
                upgrade_failed: None,
                ended: Vec::new(),
            },
        });
        (hold, marks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exited_from_msg_parses_hold_2_4_identity_and_timestamp() {
        let m = json!({"m": "exited", "handle": 4, "code": 7, "at_ms": 123456, "id": "t1", "created_at": 999});
        match Told::exited_from_msg(&m) {
            Told::Exited { exit, id, created_at } => {
                assert_eq!(exit, Exit { code: Some(7), signal: None, at_ms: Some(123456) });
                assert_eq!(id.as_deref(), Some("t1"));
                assert_eq!(created_at, Some(999));
            }
            other => panic!("expected Exited, got {other:?}"),
        }
        // Hold 2.3 `exited` without `at_ms`/`id`/`created_at` still parses cleanly.
        let old = json!({"m": "exited", "handle": 4, "signal": 15});
        match Told::exited_from_msg(&old) {
            Told::Exited { exit, id, created_at } => {
                assert_eq!(exit, Exit { code: None, signal: Some(15), at_ms: None });
                assert_eq!(id, None);
                assert_eq!(created_at, None);
            }
            other => panic!("expected Exited, got {other:?}"),
        }
    }

    #[test]
    fn early_exited_before_terms_done_is_replayed_in_wait_go() {
        use std::os::fd::{AsFd, IntoRawFd};

        let (holder_end, brain_end) = link::pair().unwrap();
        let listener =
            rustix::net::socket(rustix::net::AddressFamily::UNIX, rustix::net::SocketType::STREAM, None).unwrap();
        let marks = g3d_hold::shm::create("g3d-hold-test-marks", 4096).unwrap();

        let peer = std::thread::spawn(move || {
            let mut rd = link::Reader::default();
            let _hello = recv(&holder_end, &mut rd);
            let welcome = json!({
                "m": "welcome",
                "hold": g3d_hold::HOLD,
                "instance": "test-inst",
                "generation": 2,
                "holder_pid": 1,
                "holder_version": "test",
                "started_at": 1,
                "max_terminals": 4,
                "log": "",
                "restarts": {"crash": 0, "watchdog": 0, "upgrade": 1},
                "last_start": {"reason": "upgrade", "at": 1},
                "trees": {"mode": "session", "why": "test"},
                "leftovers": [],
                "upgrades": 0,
                "ended": [],
            });
            link::send_blocking(holder_end.as_fd(), &welcome, &[listener.as_fd(), marks.as_fd()]).unwrap();
            // 1. An `exited` arriving before `terms_done` for a handle the candidate was never sent.
            link::send_blocking(
                holder_end.as_fd(),
                &json!({"m": "exited", "handle": 99, "code": 42, "at_ms": 5555, "id": "killed-t", "created_at": 777}),
                &[],
            )
            .unwrap();
            // 2. An `exited` arriving before its own `term` (live terminal exiting during Cutting):
            //    must be pruned after `terms_done` because `Held` already carries its exit status.
            link::send_blocking(
                holder_end.as_fd(),
                &json!({"m": "exited", "handle": 7, "code": 0, "at_ms": 5556, "id": "live-t", "created_at": 778}),
                &[],
            )
            .unwrap();
            let term_fd =
                rustix::net::socket(rustix::net::AddressFamily::UNIX, rustix::net::SocketType::STREAM, None).unwrap();
            link::send_blocking(
                holder_end.as_fd(),
                &json!({
                    "m": "term",
                    "handle": 7,
                    "slot": 0,
                    "id": "live-t",
                    "pid": 1234,
                    "meta": {"created_at": 778},
                    "exit": {"code": 0},
                    "ended_at": 5556,
                }),
                &[term_fd.as_fd()],
            )
            .unwrap();
            link::send_blocking(holder_end.as_fd(), &json!({"m": "terms_done", "count": 1}), &[]).unwrap();
            // 3. A post-`terms_done` `exited` arriving before `go` must follow the replayed one.
            link::send_blocking(
                holder_end.as_fd(),
                &json!({"m": "exited", "handle": 100, "code": 9, "at_ms": 5557, "id": "later-t", "created_at": 779}),
                &[],
            )
            .unwrap();
            link::send_blocking(holder_end.as_fd(), &json!({"m": "go"}), &[]).unwrap();
        });

        let mut started = start(brain_end.into_raw_fd(), "test-engine");
        assert_eq!(started.terms.len(), 1);
        assert_eq!(started.terms[0].handle, 7);
        assert_eq!(started.terms[0].exit, Some(Exit { code: Some(0), signal: None, at_ms: Some(5556) }));
        let seen = Mutex::new(Vec::new());
        started.wait_go(&|h, told| {
            seen.lock().unwrap().push((h, told));
        });
        peer.join().unwrap();

        let got = seen.into_inner().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 99);
        match &got[0].1 {
            Told::Exited { exit, id, created_at } => {
                assert_eq!(*exit, Exit { code: Some(42), signal: None, at_ms: Some(5555) });
                assert_eq!(id.as_deref(), Some("killed-t"));
                assert_eq!(*created_at, Some(777));
            }
            other => panic!("expected Exited, got {other:?}"),
        }
        assert_eq!(got[1].0, 100);
        match &got[1].1 {
            Told::Exited { exit, id, created_at } => {
                assert_eq!(*exit, Exit { code: Some(9), signal: None, at_ms: Some(5557) });
                assert_eq!(id.as_deref(), Some("later-t"));
                assert_eq!(*created_at, Some(779));
            }
            other => panic!("expected Exited, got {other:?}"),
        }
    }
}
