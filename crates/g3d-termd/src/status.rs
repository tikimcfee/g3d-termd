//! The status document (PROTOCOL.md "`status_follow`", DESIGN.md "Status"): one document any
//! client renders as it is: the daemon, every terminal and its subscribers, recent errors.
//!
//! Owner threads publish what only they know into each terminal's [`TermStats`] (atomics, and a
//! small mutex for what changes rarely) as it changes, and sample the rest on their own idle tick;
//! the status tick reads those and never sends an owner thread a command. One tick builds one
//! document, serializes it once, and the same bytes go to every follower that is due: pushed on
//! change, no sooner than the follower's interval, a keepalive with fresh gauges when nothing
//! changes, and dropped (never queued) for a follower still behind on its previous one.

use crate::hold::Leftover;
use crate::out::{ConnOut, Kind, SubShared, Wake};
use crate::owner::Registry;
use g3d_hold::tree::{Proc, Tree, Trees};
use g3d_wire::frame::{self, ty};
use g3d_wire::*;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn ms_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// What an owner thread publishes about its terminal for the status tick.
#[derive(Default)]
pub struct TermStats {
    /// Input bytes clients have sent it, in all.
    pub in_bytes: AtomicU64,
    /// When output last arrived (ms since the epoch; 0 = never under this brain).
    pub last_output_at: AtomicU64,
    /// Input waiting for the program to read it.
    pub input_queued: AtomicU64,
    /// The paste streaming into it now.
    pub paste: Mutex<Option<StatusPaste>>,
    /// The crash-restore blobs the holder keeps for it (the newest two).
    pub snapshot_bytes: AtomicU64,
    /// The `seq` a crash now would bring it back to (its newest save's); `u64::MAX` while a
    /// restore that was not exact waits for its first save.
    pub saved_seq: AtomicU64,
    pub slow: Mutex<SlowStats>,
}

/// What changes rarely, or is sampled on the owner's idle tick.
#[derive(Default)]
pub struct SlowStats {
    pub pwd: String,
    /// `live`, `blocked`, `paused`.
    pub flow: &'static str,
    pub scrollback_rows: u64,
    pub memory: TermMemory,
    /// How it came back at this brain's start; `None` when it started under this brain.
    pub restored: Option<&'static str>,
    /// With `restored`: its output the previous brain read and never saved.
    pub unseen: u64,
    /// (1.9, feature `writer_meta`) Most recent interactive writer still subscribed.
    pub last_writer: Option<WriterInfo>,
    pub subs: Vec<SubStat>,
}

/// One subscription as its owner thread last published it; its queue and lag are read live.
pub struct SubStat {
    pub conn: u64,
    pub role: Role,
    pub mode: Mode,
    pub flow: Flow,
    pub view: u64,
    pub viewport: Option<Size>,
    pub suspended: bool,
    pub shared: Arc<SubShared>,
}

/// The recent errors: the last `keep` distinct `(code, terminal)` pairs, newest first, each with
/// its first and latest time and a count (the page-side log storm brake's coalescing, applied to
/// the daemon). They are for people; nothing depends on reading them.
pub struct Errors {
    keep: usize,
    ring: Mutex<VecDeque<StatusError>>,
}

impl Errors {
    pub fn new(keep: usize) -> Self {
        Errors { keep, ring: Mutex::new(VecDeque::new()) }
    }

    pub fn record(&self, code: &str, id: Option<&str>, message: impl Into<String>) {
        self.record_at(code, id, message, ms_now());
    }

    pub fn record_at(&self, code: &str, id: Option<&str>, message: impl Into<String>, at: u64) {
        if self.keep == 0 {
            return;
        }
        let mut r = self.ring.lock().unwrap();
        let message = message.into();
        let e = match r.iter().position(|e| e.code == code && e.id.as_deref() == id) {
            Some(i) => {
                let mut e = r.remove(i).expect("in range");
                e.count += 1;
                e.at = at;
                e.message = message;
                e
            }
            None => StatusError { code: code.into(), message, first_at: at, at, count: 1, id: id.map(Into::into) },
        };
        r.push_front(e);
        r.truncate(self.keep);
    }

    fn list(&self) -> Vec<StatusError> {
        self.ring.lock().unwrap().iter().cloned().collect()
    }
}

/// Resident memory of a process, in bytes: `/proc/<pid>/statm` on Linux, `proc_pidinfo` on macOS.
#[cfg(target_os = "linux")]
pub fn rss(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf with a valid name.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (page > 0).then(|| pages * page as u64)
}

/// Resident memory of a process, in bytes: `/proc/<pid>/statm` on Linux, `proc_pidinfo` on macOS.
#[cfg(target_os = "macos")]
pub fn rss(pid: u32) -> Option<u64> {
    // SAFETY: proc_pidinfo fills a proc_taskinfo we own, of exactly the size we pass.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info.pti_resident_size)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn rss(_pid: u32) -> Option<u64> {
    None
}

/// What the document says about this brain and its holder that doesn't change while it runs.
pub struct BrainInfo {
    pub ns: Option<String>,
    pub socket: String,
    pub log: String,
    pub instance: String,
    pub holder_started_at: u64,
    pub holder_pid: u32,
    pub holder_version: String,
    pub hold: [u64; 2],
    pub generation: u64,
    pub started_at: u64,
    pub restarts: BrainRestarts,
    pub last_start: BrainStart,
    pub snapshot_interval_ms: u64,
    /// How the namespace knows each terminal's processes.
    pub trees: Trees,
    /// Times the holder has re-exec'd.
    pub holder_upgrades: u64,
}

/// The status settings (`--status-*`).
#[derive(Clone, Copy)]
pub struct Settings {
    /// A follower that names no interval gets this.
    pub interval: Duration,
    /// The range a follower's interval is clamped to.
    pub min: Duration,
    pub max: Duration,
    /// With nothing changing, a follower still gets a document this often (fresh gauges).
    pub keepalive: Duration,
    /// Rates are bytes over this window.
    pub rate_window: Duration,
}

/// A connection's name and peer, for its subscribers' rows.
struct ConnMeta {
    client: String,
    pid: Option<u32>,
}

struct Follower {
    out: Arc<ConnOut>,
    /// Counts this follower's queued status frame: one still unwritten means it is behind.
    shared: Arc<SubShared>,
    interval: Duration,
    last_push: Option<Instant>,
    last_key: u64,
    /// Output or input flowed since its last push: the rates moved, so the next interval counts.
    active: bool,
}

/// Rate samples per terminal: `(when, seq, input bytes)`, the window's worth.
#[derive(Default)]
struct Rates {
    samples: HashMap<u32, VecDeque<(Instant, u64, u64)>>,
}

/// The status side of the brain: who follows, the rates, the errors, the static facts.
pub struct Hub {
    pub info: BrainInfo,
    pub settings: Settings,
    pub errors: Arc<Errors>,
    conns: Mutex<HashMap<u64, ConnMeta>>,
    followers: Mutex<HashMap<u64, Follower>>,
    joined: tokio::sync::Notify,
    rates: Mutex<Rates>,
    /// What ended terminals left running, as the holder reports it.
    leftovers: Mutex<Vec<Leftover>>,
    /// The latest closes, newest first, at most `closes_max`.
    closes: Mutex<VecDeque<StatusClose>>,
    closes_max: usize,
}

fn status_procs(p: &[Proc]) -> Vec<StatusProc> {
    p.iter().map(|p| StatusProc { pid: p.pid as u32, comm: p.comm.clone() }).collect()
}

impl Hub {
    pub fn new(
        info: BrainInfo,
        settings: Settings,
        errors: Arc<Errors>,
        leftovers: Vec<Leftover>,
        closes_max: usize,
    ) -> Arc<Self> {
        Arc::new(Hub {
            info,
            settings,
            errors,
            conns: Mutex::new(HashMap::new()),
            followers: Mutex::new(HashMap::new()),
            joined: tokio::sync::Notify::new(),
            rates: Mutex::new(Rates::default()),
            leftovers: Mutex::new(leftovers),
            closes: Mutex::new(VecDeque::new()),
            closes_max,
        })
    }

    /// The holder's `killed`: one close's report.
    pub fn closed(&self, m: &serde_json::Value) {
        let steps: Vec<StatusCloseStep> = m
            .get("steps")
            .and_then(|s| s.as_array())
            .map(|a| {
                a.iter()
                    .map(|s| StatusCloseStep {
                        signal: s.get("signal").and_then(|x| x.as_str()).unwrap_or("?").to_owned(),
                        procs: s
                            .get("procs")
                            .and_then(|p| p.as_array())
                            .map(|p| {
                                p.iter()
                                    .map(|p| StatusProc {
                                        pid: p.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
                                        comm: p.get("comm").and_then(|x| x.as_str()).unwrap_or("").to_owned(),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let id = m.get("id").and_then(|x| x.as_str()).unwrap_or("?").to_owned();
        if let Some(k) = steps.iter().find(|s| s.signal == "KILL" && !s.procs.is_empty()) {
            let who: Vec<String> = k.procs.iter().map(|p| format!("{} {}", p.pid, p.comm)).collect();
            self.errors.record(
                "killed",
                Some(&id),
                format!("{} outlived SIGHUP and SIGTERM when it closed and was SIGKILLed: {}", id, who.join(", ")),
            );
        }
        let close = StatusClose { id, at: m.get("at").and_then(|x| x.as_u64()).unwrap_or_else(ms_now), steps };
        let mut c = self.closes.lock().unwrap();
        c.push_front(close);
        c.truncate(self.closes_max);
    }

    pub fn leftover(&self, l: Leftover) {
        let mut v = self.leftovers.lock().unwrap();
        v.retain(|x| x.handle != l.handle);
        v.push(l);
    }

    pub fn leftover_gone(&self, handle: u32) {
        self.leftovers.lock().unwrap().retain(|x| x.handle != handle);
    }

    /// Something an ended terminal left running (a `nohup` job) still runs.
    pub fn has_leftovers(&self) -> bool {
        !self.leftovers.lock().unwrap().is_empty()
    }

    /// Every tree the namespace holds: the live terminals' (their pids) and the leftovers'.
    pub fn all_trees(&self, reg: &Registry) -> Vec<Tree> {
        let mut t: Vec<Tree> =
            reg.all().iter().map(|t| self.info.trees.tree_of(t.handle, t.info.lock().unwrap().pid as i32)).collect();
        t.extend(self.leftovers.lock().unwrap().iter().map(|l| l.tree.clone()));
        t
    }

    pub fn conn_open(&self, conn: u64, client: &str, pid: Option<u32>) {
        self.conns.lock().unwrap().insert(conn, ConnMeta { client: client.to_owned(), pid });
    }

    pub fn conn_closed(&self, conn: u64) {
        self.conns.lock().unwrap().remove(&conn);
        self.followers.lock().unwrap().remove(&conn);
    }

    /// The interval a follower asking for `ms` gets.
    pub fn clamp(&self, ms: Option<u64>) -> Duration {
        let s = &self.settings;
        ms.map_or(s.interval, Duration::from_millis).clamp(s.min, s.max)
    }

    /// Starts (or re-times) a follower. Its first document goes out on the next tick, at once.
    pub fn follow(&self, conn: u64, out: Arc<ConnOut>, interval: Duration) {
        let mut f = self.followers.lock().unwrap();
        match f.get_mut(&conn) {
            Some(x) => x.interval = interval,
            None => {
                let shared = Arc::new(SubShared::new(Arc::new(Wake::new().expect("wake fd"))));
                f.insert(conn, Follower { out, shared, interval, last_push: None, last_key: 0, active: false });
            }
        }
        drop(f);
        self.joined.notify_one();
    }

    pub fn unfollow(&self, conn: u64) -> bool {
        self.followers.lock().unwrap().remove(&conn).is_some()
    }

    /// Takes one rate sample of every terminal and forgets the ones gone. Returns whether any
    /// terminal produced output or took input since the last sample.
    fn sample(&self, reg: &Registry) -> bool {
        let mut moved = false;
        let now = Instant::now();
        let window = self.settings.rate_window;
        let mut r = self.rates.lock().unwrap();
        let live: Vec<_> = reg.all();
        r.samples.retain(|h, _| live.iter().any(|t| t.handle == *h));
        let now_ms = ms_now();
        for t in live {
            let (seq, created_at) = {
                let i = t.info.lock().unwrap();
                (i.seq, i.created_at)
            };
            let input = t.stats.in_bytes.load(SeqCst);
            let fresh = !r.samples.contains_key(&t.handle);
            let q = r.samples.entry(t.handle).or_default();
            // A terminal started under this brain had nothing at its start: that is its first
            // sample, so a burst before the next tick still counts in its rate.
            if fresh && t.stats.slow.lock().unwrap().restored.is_none() {
                let age = Duration::from_millis(now_ms.saturating_sub(created_at));
                if let Some(at) = now.checked_sub(age).filter(|_| age < window) {
                    q.push_back((at, 0, 0));
                }
            }
            q.push_back((now, seq, input));
            if let [.., a, b] = q.make_contiguous() {
                moved |= a.1 != b.1 || a.2 != b.2;
            }
            // Keep one sample at or past the window's start, so the rate spans the whole window.
            while q.len() > 2 && now.duration_since(q[1].0) >= window {
                q.pop_front();
            }
        }
        moved
    }

    /// Bytes per second over the window: `(out, in)`. Zero exactly when nothing moved in it.
    fn rate(&self, handle: u32) -> (u64, u64) {
        let r = self.rates.lock().unwrap();
        let Some(q) = r.samples.get(&handle) else { return (0, 0) };
        let (Some(first), Some(last)) = (q.front(), q.back()) else { return (0, 0) };
        let dt = last.0.duration_since(first.0).as_secs_f64();
        if dt <= 0.0 {
            return (0, 0);
        }
        let per = |d: u64| if d == 0 { 0 } else { ((d as f64 / dt).round() as u64).max(1) };
        (per(last.1.saturating_sub(first.1)), per(last.2.saturating_sub(first.2)))
    }

    /// The document now; `leaving` (why, one of `g3d_wire::exit_reason`'s values) only in the last
    /// one before the namespace goes.
    pub fn build(&self, reg: &Registry, connections: u64, env: StatusEnv, leaving: Option<&str>) -> Status {
        let live = reg.all();
        let leftovers = self.leftovers.lock().unwrap().clone();
        let mut trees: Vec<Tree> =
            live.iter().map(|t| self.info.trees.tree_of(t.handle, t.info.lock().unwrap().pid as i32)).collect();
        trees.extend(leftovers.iter().map(|l| l.tree.clone()));
        let mut members = self.info.trees.members_many(&trees).into_iter();
        let conns = self.conns.lock().unwrap();
        let mut snapshot_bytes = 0;
        let terminals = live
            .into_iter()
            .map(|t| {
                let processes = Some(members.next().map_or(0, |m| m.len() as u64));
                let i = t.info.lock().unwrap().clone();
                let s = &t.stats;
                snapshot_bytes += s.snapshot_bytes.load(SeqCst);
                let slow = s.slow.lock().unwrap();
                let (out_bps, in_bps) = self.rate(t.handle);
                let last = s.last_output_at.load(SeqCst);
                let saved = s.saved_seq.load(SeqCst);
                StatusTerminal {
                    id: i.id,
                    handle: i.handle,
                    pid: i.pid,
                    argv: i.argv,
                    login: t.login,
                    cwd: i.cwd,
                    pwd: (!slow.pwd.is_empty()).then(|| slow.pwd.clone()),
                    title: i.title,
                    label: i.label,
                    cols: i.cols,
                    rows: i.rows,
                    alt: i.alt,
                    created_at: i.created_at,
                    seq: i.seq,
                    out_bps,
                    in_bps,
                    last_output_at: (last != 0).then_some(last),
                    flow: if slow.flow.is_empty() { "live" } else { slow.flow }.to_owned(),
                    input_queued: s.input_queued.load(SeqCst),
                    scrollback_rows: slow.scrollback_rows,
                    memory: slow.memory,
                    restored: slow.restored.map(Into::into),
                    unseen: slow.restored.map(|_| slow.unseen),
                    saved_seq: (saved != u64::MAX).then_some(saved),
                    processes,
                    paste: s.paste.lock().unwrap().clone(),
                    owner: i.owner,
                    last_writer: slow.last_writer.clone(),
                    subscribers: slow
                        .subs
                        .iter()
                        .map(|x| {
                            let m = conns.get(&x.conn);
                            StatusSubscriber {
                                conn: x.conn,
                                client: m.map_or_else(String::new, |m| m.client.clone()),
                                pid: m.and_then(|m| m.pid),
                                role: x.role,
                                mode: x.mode,
                                flow: x.flow,
                                queued: x.shared.queued.load(SeqCst) as u64,
                                lagging: x.shared.lagging.load(SeqCst),
                                lags: x.shared.lags.load(SeqCst),
                                view: x.view,
                                viewport: x.viewport,
                                suspended: x.suspended,
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        drop(conns);
        let i = &self.info;
        Status {
            at: ms_now(),
            daemon: StatusDaemon {
                version: crate::VERSION.into(),
                engine: crate::server::ENGINE.into(),
                proto: PROTO,
                ns: i.ns.clone(),
                socket: i.socket.clone(),
                log: i.log.clone(),
                exiting: leaving.is_some(),
                exit_reason: leaving.map(str::to_owned),
                instance: i.instance.clone(),
                started_at: i.holder_started_at,
                connections,
                holder: StatusHolder {
                    pid: i.holder_pid,
                    version: i.holder_version.clone(),
                    hold: i.hold,
                    rss: rss(i.holder_pid),
                    upgrades: i.holder_upgrades,
                },
                brain: StatusBrain {
                    pid: std::process::id(),
                    generation: i.generation,
                    started_at: i.started_at,
                    rss: rss(std::process::id()),
                    restarts: i.restarts,
                    last_start: i.last_start.clone(),
                },
                snapshots: StatusSnapshots { interval_ms: i.snapshot_interval_ms, bytes: snapshot_bytes },
                env,
                trees: Some(match &i.trees {
                    Trees::Cgroup { unit, .. } => {
                        StatusTrees { mode: "cgroup".into(), unit: Some(unit.clone()), why: None }
                    }
                    Trees::Session { why } => {
                        StatusTrees { mode: "session".into(), unit: None, why: Some(why.clone()) }
                    }
                }),
                leftovers: leftovers
                    .iter()
                    .map(|l| StatusLeftover {
                        id: l.id.clone(),
                        pid: l.pid,
                        since: l.since,
                        processes: status_procs(&members.next().unwrap_or_default()),
                    })
                    .filter(|l| !l.processes.is_empty())
                    .collect(),
                closes: self.closes.lock().unwrap().iter().cloned().collect(),
            },
            terminals,
            errors: self.errors.list(),
        }
    }

    /// One status tick: sample the rates, and when anyone follows, build the document and push
    /// it to every follower that is due. Returns how long until the next tick.
    pub fn tick(&self, reg: &Registry, connections: u64, env: impl FnOnce() -> StatusEnv) -> Duration {
        // Output or input since the last tick: an interval in which a terminal produced output or
        // took input counts as a change (its rate moved). A rate still decaying over its window
        // after the bytes stopped doesn't; its crossing to zero is a change of the key.
        let active = self.sample(reg);
        let mut f = self.followers.lock().unwrap();
        if f.is_empty() {
            return self.settings.interval;
        }
        let doc = self.build(reg, connections, env(), None);
        let key = change_key(&doc);
        let now = Instant::now();
        let mut bytes: Option<Arc<[u8]>> = None;
        for x in f.values_mut() {
            x.active |= active;
            let since = x.last_push.map(|t| now.duration_since(t));
            let due = match since {
                None => true,
                Some(d) => (d >= x.interval && (x.key_changed(key) || x.active)) || d >= self.settings.keepalive,
            };
            if !due {
                continue;
            }
            if x.shared.queued.load(SeqCst) > 0 {
                continue; // behind on its last one: this one is dropped, the next replaces it
            }
            let body = bytes.get_or_insert_with(|| encode_event(&doc)).clone();
            let mut head = Vec::with_capacity(frame::HEADER_LEN);
            frame::put_header(&mut head, ty::EVENT, 0, body.len());
            x.out.sub_frame(&x.shared, Kind::Event, head, Some(body));
            x.last_push = Some(now);
            x.last_key = key;
            x.active = false;
        }
        f.values().map(|x| x.interval).min().unwrap_or(self.settings.interval)
    }

    /// The last document every follower gets before the namespace leaves: `exiting: true`, why
    /// (`exit_reason`), every terminal gone. Their connections close after it. Returns the
    /// connections told.
    pub fn farewell(&self, reg: &Registry, connections: u64, env: StatusEnv, reason: &str) -> Vec<u64> {
        let f = self.followers.lock().unwrap();
        if f.is_empty() {
            return Vec::new();
        }
        let body = encode_event(&self.build(reg, connections, env, Some(reason)));
        for x in f.values() {
            let mut head = Vec::with_capacity(frame::HEADER_LEN);
            frame::put_header(&mut head, ty::EVENT, 0, body.len());
            x.out.frame_and_close_after_drain([head, body.to_vec()].concat());
        }
        f.keys().copied().collect()
    }

    /// Waits until someone follows (the tick sleeps longer with no one to tell).
    pub async fn joined(&self) {
        self.joined.notified().await;
    }

    /// Whether connection `conn` follows the status document (it hears a namespace's end there).
    pub fn follows(&self, conn: u64) -> bool {
        self.followers.lock().unwrap().contains_key(&conn)
    }
}

impl Follower {
    fn key_changed(&self, key: u64) -> bool {
        self.last_key != key
    }
}

#[derive(serde::Serialize)]
struct StatusEventRef<'a> {
    ev: &'static str,
    #[serde(flatten)]
    doc: &'a Status,
}

fn encode_event(doc: &Status) -> Arc<[u8]> {
    // `{"ev":"status", …the document}`, byte-for-byte identical to `Event::Status(Box::new(doc.clone()))`.
    let mut buf = Vec::with_capacity(2048 + doc.terminals.len().saturating_mul(1024));
    serde_json::to_writer(&mut buf, &StatusEventRef { ev: "status", doc }).expect("status serializes");
    Arc::from(buf)
}

/// What "changed" compares: every field but the sampled gauges (the time, RSS, a terminal's
/// memory and history rows, the snapshot store's size) and the rates, which count only as
/// whether they are zero.
///
/// Every struct and enum reachable from [`Status`] is exhaustively destructured/matched here so
/// adding a new field or variant to `g3d_wire::Status` fails to compile until explicitly hashed or
/// skipped.
pub fn change_key(doc: &Status) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let Status { at: _, daemon, terminals, errors } = doc;
    hash_daemon(daemon, &mut h);
    hash_slice(terminals, &mut h, hash_terminal);
    hash_slice(errors, &mut h, hash_error);
    h.finish()
}

fn hash_opt<T, H: Hasher>(opt: Option<&T>, h: &mut H, f: impl FnOnce(&T, &mut H)) {
    match opt {
        None => 0u8.hash(h),
        Some(v) => {
            1u8.hash(h);
            f(v, h);
        }
    }
}

fn hash_slice<T, H: Hasher>(items: &[T], h: &mut H, mut f: impl FnMut(&T, &mut H)) {
    items.len().hash(h);
    for item in items {
        f(item, h);
    }
}

fn hash_daemon<H: Hasher>(daemon: &StatusDaemon, h: &mut H) {
    let StatusDaemon {
        version,
        engine,
        proto,
        ns,
        socket,
        log,
        exiting,
        exit_reason,
        instance,
        started_at,
        connections,
        holder,
        brain,
        snapshots,
        env,
        trees,
        leftovers,
        closes,
    } = daemon;
    version.hash(h);
    engine.hash(h);
    proto.hash(h);
    ns.hash(h);
    socket.hash(h);
    log.hash(h);
    exiting.hash(h);
    exit_reason.hash(h);
    instance.hash(h);
    started_at.hash(h);
    connections.hash(h);
    hash_holder(holder, h);
    hash_brain(brain, h);
    hash_snapshots(snapshots, h);
    hash_env(env, h);
    hash_opt(trees.as_ref(), h, hash_trees);
    hash_slice(leftovers, h, hash_leftover);
    hash_slice(closes, h, hash_close);
}

fn hash_holder<H: Hasher>(holder: &StatusHolder, h: &mut H) {
    let StatusHolder { pid, version, hold, rss: _, upgrades } = holder;
    pid.hash(h);
    version.hash(h);
    hold.hash(h);
    upgrades.hash(h);
}

fn hash_brain<H: Hasher>(brain: &StatusBrain, h: &mut H) {
    let StatusBrain { pid, generation, started_at, rss: _, restarts, last_start } = brain;
    pid.hash(h);
    generation.hash(h);
    started_at.hash(h);
    hash_brain_restarts(restarts, h);
    hash_brain_start(last_start, h);
}

fn hash_brain_restarts<H: Hasher>(restarts: &BrainRestarts, h: &mut H) {
    let BrainRestarts { crash, watchdog, upgrade } = restarts;
    crash.hash(h);
    watchdog.hash(h);
    upgrade.hash(h);
}

fn hash_brain_start<H: Hasher>(start: &BrainStart, h: &mut H) {
    let BrainStart { reason, at, exit, failed_at, restored, unseen } = start;
    reason.hash(h);
    at.hash(h);
    hash_opt(exit.as_ref(), h, hash_exit_status);
    failed_at.hash(h);
    hash_restored_counts(restored, h);
    unseen.hash(h);
}

fn hash_exit_status<H: Hasher>(exit: &ExitStatus, h: &mut H) {
    let ExitStatus { code, signal } = exit;
    code.hash(h);
    signal.hash(h);
}

fn hash_restored_counts<H: Hasher>(counts: &RestoredCounts, h: &mut H) {
    let RestoredCounts { exact, snapshot, blank } = counts;
    exact.hash(h);
    snapshot.hash(h);
    blank.hash(h);
}

fn hash_snapshots<H: Hasher>(snapshots: &StatusSnapshots, h: &mut H) {
    let StatusSnapshots { interval_ms, bytes: _ } = snapshots;
    interval_ms.hash(h);
}

fn hash_env<H: Hasher>(env: &StatusEnv, h: &mut H) {
    let StatusEnv { source, config, warnings } = env;
    source.hash(h);
    hash_env_config(config, h);
    warnings.hash(h);
}

fn hash_env_config<H: Hasher>(config: &StatusEnvConfig, h: &mut H) {
    let StatusEnvConfig { path, state, error } = config;
    path.hash(h);
    state.hash(h);
    error.hash(h);
}

fn hash_trees<H: Hasher>(trees: &StatusTrees, h: &mut H) {
    let StatusTrees { mode, unit, why } = trees;
    mode.hash(h);
    unit.hash(h);
    why.hash(h);
}

fn hash_leftover<H: Hasher>(leftover: &StatusLeftover, h: &mut H) {
    // `processes` is a gauge: leftover children come and go.
    let StatusLeftover { id, pid, since, processes: _ } = leftover;
    id.hash(h);
    pid.hash(h);
    since.hash(h);
}

fn hash_close<H: Hasher>(close: &StatusClose, h: &mut H) {
    let StatusClose { id, at, steps } = close;
    id.hash(h);
    at.hash(h);
    hash_slice(steps, h, hash_close_step);
}

fn hash_close_step<H: Hasher>(step: &StatusCloseStep, h: &mut H) {
    let StatusCloseStep { signal, procs } = step;
    signal.hash(h);
    hash_slice(procs, h, hash_proc);
}

fn hash_proc<H: Hasher>(proc: &StatusProc, h: &mut H) {
    let StatusProc { pid, comm } = proc;
    pid.hash(h);
    comm.hash(h);
}

fn hash_terminal<H: Hasher>(terminal: &StatusTerminal, h: &mut H) {
    let StatusTerminal {
        id,
        handle,
        pid,
        argv,
        login,
        cwd,
        pwd,
        title,
        label,
        cols,
        rows,
        alt,
        created_at,
        seq,
        out_bps,
        in_bps,
        last_output_at,
        flow,
        input_queued,
        // Gauges, sampled together about once a second: the sample that follows a burst of
        // output is not a reason for a document of its own.
        scrollback_rows: _,
        memory: TermMemory { resident: _, compressed: _ },
        restored,
        unseen,
        saved_seq,
        // A gauge: a shell's commands come and go.
        processes: _,
        paste,
        owner,
        last_writer,
        subscribers,
    } = terminal;
    id.hash(h);
    handle.hash(h);
    pid.hash(h);
    argv.hash(h);
    login.hash(h);
    cwd.hash(h);
    pwd.hash(h);
    title.hash(h);
    label.hash(h);
    cols.hash(h);
    rows.hash(h);
    alt.hash(h);
    created_at.hash(h);
    seq.hash(h);
    (*out_bps > 0).hash(h);
    (*in_bps > 0).hash(h);
    last_output_at.hash(h);
    flow.hash(h);
    input_queued.hash(h);
    restored.hash(h);
    unseen.hash(h);
    saved_seq.hash(h);
    hash_opt(paste.as_ref(), h, hash_paste);
    hash_opt(owner.as_ref(), h, hash_owner);
    hash_opt(last_writer.as_ref(), h, hash_writer);
    hash_slice(subscribers, h, hash_subscriber);
}

fn hash_paste<H: Hasher>(paste: &StatusPaste, h: &mut H) {
    let StatusPaste { conn, since, written, idle_since } = paste;
    conn.hash(h);
    since.hash(h);
    written.hash(h);
    idle_since.hash(h);
}

fn hash_owner<H: Hasher>(owner: &OwnerInfo, h: &mut H) {
    let OwnerInfo { conn, client, transient } = owner;
    conn.hash(h);
    client.hash(h);
    transient.hash(h);
}

fn hash_writer<H: Hasher>(writer: &WriterInfo, h: &mut H) {
    let WriterInfo { conn, client } = writer;
    conn.hash(h);
    client.hash(h);
}

fn hash_subscriber<H: Hasher>(sub: &StatusSubscriber, h: &mut H) {
    // `queued` depth moves with every frame; whether it is lagging is the state.
    let StatusSubscriber { conn, client, pid, role, mode, flow, queued: _, lagging, lags, view, viewport, suspended } =
        sub;
    conn.hash(h);
    client.hash(h);
    pid.hash(h);
    match role {
        Role::Watch => 0u8,
        Role::Attach => 1,
        Role::Own => 2,
    }
    .hash(h);
    match mode {
        Mode::Raw => 0u8,
        Mode::None => 1,
        Mode::Cells => 2,
    }
    .hash(h);
    match flow {
        Flow::Lossy => 0u8,
        Flow::Block => 1,
    }
    .hash(h);
    lagging.hash(h);
    lags.hash(h);
    view.hash(h);
    hash_opt(viewport.as_ref(), h, hash_size);
    suspended.hash(h);
}

fn hash_size<H: Hasher>(size: &Size, h: &mut H) {
    let Size { cols, rows } = size;
    cols.hash(h);
    rows.hash(h);
}

fn hash_error<H: Hasher>(err: &StatusError, h: &mut H) {
    let StatusError { code, message, first_at, at, count, id } = err;
    code.hash(h);
    message.hash(h);
    first_at.hash(h);
    at.hash(h);
    count.hash(h);
    id.hash(h);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;

    struct BenchStats {
        p50_us: f64,
        p95_us: f64,
        mean_us: f64,
        total_ms: f64,
    }

    fn summarize_ns(samples_ns: &mut [u64]) -> BenchStats {
        assert!(!samples_ns.is_empty());
        samples_ns.sort_unstable();
        let n = samples_ns.len();
        let sum_ns: u128 = samples_ns.iter().map(|&x| u128::from(x)).sum();
        let p50_idx = (n * 50).div_ceil(100).saturating_sub(1).min(n - 1);
        let p95_idx = (n * 95).div_ceil(100).saturating_sub(1).min(n - 1);
        BenchStats {
            p50_us: samples_ns[p50_idx] as f64 / 1_000.0,
            p95_us: samples_ns[p95_idx] as f64 / 1_000.0,
            mean_us: (sum_ns as f64 / n as f64) / 1_000.0,
            total_ms: sum_ns as f64 / 1_000_000.0,
        }
    }

    fn realistic_status_200() -> Status {
        let mut terminals = Vec::with_capacity(200);
        for i in 0u32..200 {
            let cols = 120 + ((i % 4) as u16) * 20;
            let rows = 40 + ((i % 3) as u16) * 10;
            let owner_conn = 100 + u64::from(i % 20);
            let owner_client = format!("viewer-client/1.0#{:02}", i % 20);
            let watcher_conn = 200 + u64::from(i % 10);
            let watcher_client = format!("status-watcher/1.0#{:02}", i % 10);

            terminals.push(StatusTerminal {
                id: format!("term-{i:03}"),
                handle: i + 1,
                pid: 50_000 + i * 7,
                argv: vec!["/bin/bash".into(), "-l".into()],
                login: true,
                cwd: format!("/srv/work/repo-{:02}", i % 20),
                pwd: Some(format!("/srv/work/repo-{:02}/crates/mod-{}", i % 20, i % 5)),
                title: format!("repo-{:02}: cargo build [term-{i:03}]", i % 20),
                label: format!("agent-{i:03}"),
                cols,
                rows,
                alt: i.is_multiple_of(10),
                created_at: 1_794_480_000_000 + u64::from(i) * 1_000,
                seq: 18_000 + u64::from(i) * 4_096,
                out_bps: if i.is_multiple_of(5) { 125_000 + u64::from(i) * 512 } else { 0 },
                in_bps: if i.is_multiple_of(10) { 16 + u64::from(i) } else { 0 },
                last_output_at: Some(1_794_519_127_000 - u64::from(i) * 10),
                flow: "live".into(),
                input_queued: 0,
                scrollback_rows: 1_500 + u64::from(i) * 37,
                memory: TermMemory {
                    resident: 1_966_080 + u64::from(i) * 8_192,
                    compressed: u64::from(i % 4) * 65_536,
                },
                restored: i.is_multiple_of(25).then(|| "snapshot".into()),
                unseen: i.is_multiple_of(25).then_some(0),
                saved_seq: Some(17_500 + u64::from(i) * 4_096),
                processes: Some(2 + u64::from(i % 5)),
                paste: None,
                owner: Some(OwnerInfo { conn: owner_conn, client: owner_client.clone(), transient: false }),
                last_writer: Some(WriterInfo { conn: owner_conn, client: owner_client.clone() }),
                subscribers: vec![
                    StatusSubscriber {
                        conn: owner_conn,
                        client: owner_client,
                        pid: Some(60_000 + (i % 20)),
                        role: Role::Own,
                        mode: Mode::Raw,
                        flow: Flow::Block,
                        queued: u64::from(i % 3) * 4_096,
                        lagging: false,
                        lags: 0,
                        view: 0,
                        viewport: Some(Size { cols, rows }),
                        suspended: false,
                    },
                    StatusSubscriber {
                        conn: watcher_conn,
                        client: watcher_client,
                        pid: Some(61_000 + (i % 10)),
                        role: Role::Watch,
                        mode: Mode::Raw,
                        flow: Flow::Lossy,
                        queued: u64::from(i % 5) * 1_024,
                        lagging: false,
                        lags: u64::from(i.is_multiple_of(17)),
                        view: 0,
                        viewport: Some(Size { cols: 120, rows: 40 }),
                        suspended: i.is_multiple_of(15),
                    },
                ],
            });
        }

        Status {
            at: 1_794_519_127_407,
            daemon: StatusDaemon {
                version: crate::VERSION.into(),
                engine: crate::server::ENGINE.into(),
                proto: PROTO,
                ns: Some("agents".into()),
                socket: "/run/user/1000/g3d/termd-agents.sock".into(),
                log: "/var/log/g3d/termd-agents.log".into(),
                exiting: false,
                exit_reason: None,
                instance: "8c1f0e7a9b2d4c55".into(),
                started_at: 1_794_518_713_751,
                connections: 42,
                holder: StatusHolder {
                    pid: 41_190,
                    version: crate::VERSION.into(),
                    hold: g3d_hold::HOLD,
                    rss: Some(3_145_728),
                    upgrades: 1,
                },
                brain: StatusBrain {
                    pid: 41_200,
                    generation: 3,
                    started_at: 1_794_519_100_000,
                    rss: Some(134_217_728),
                    restarts: BrainRestarts { crash: 1, watchdog: 0, upgrade: 1 },
                    last_start: BrainStart {
                        reason: "upgrade".into(),
                        at: 1_794_519_100_000,
                        exit: None,
                        failed_at: None,
                        restored: RestoredCounts { exact: 198, snapshot: 2, blank: 0 },
                        unseen: 512,
                    },
                },
                snapshots: StatusSnapshots { interval_ms: 2_000, bytes: 183_500_800 },
                env: StatusEnv {
                    source: "systemd-user".into(),
                    config: StatusEnvConfig { path: "/etc/g3d/termd.toml".into(), state: "loaded".into(), error: None },
                    warnings: Vec::new(),
                },
                trees: Some(StatusTrees {
                    mode: "cgroup".into(),
                    unit: Some("g3d-termd-agents-41180.service".into()),
                    why: None,
                }),
                leftovers: vec![
                    StatusLeftover {
                        id: "leftover-01".into(),
                        pid: 41_260,
                        since: 1_794_519_000_000,
                        processes: vec![
                            StatusProc { pid: 41_266, comm: "sleep".into() },
                            StatusProc { pid: 41_267, comm: "tee".into() },
                        ],
                    },
                    StatusLeftover {
                        id: "leftover-02".into(),
                        pid: 41_280,
                        since: 1_794_519_020_000,
                        processes: vec![StatusProc { pid: 41_285, comm: "tail".into() }],
                    },
                ],
                closes: vec![StatusClose {
                    id: "closed-01".into(),
                    at: 1_794_519_050_000,
                    steps: vec![StatusCloseStep {
                        signal: "HUP".into(),
                        procs: vec![StatusProc { pid: 41_270, comm: "bash".into() }],
                    }],
                }],
            },
            terminals,
            errors: vec![StatusError {
                code: "brain_crash".into(),
                message: "brain exited on SIGSEGV; 2 screens restored from snapshots, 512 bytes unseen".into(),
                first_at: 1_794_519_099_900,
                at: 1_794_519_099_900,
                count: 1,
                id: None,
            }],
        }
    }

    #[test]
    #[ignore = "a measurement: run it by name with --release -- --ignored --nocapture"]
    fn bench_b2_status_200() {
        const WARMUP: usize = 50;
        const ITERS: usize = 2_000;
        const TICK_US: f64 = 250_000.0; // 4 Hz = 250 ms tick
        const CHANGE_RATE: f64 = 0.10; // 10% of ticks encode and push a status event

        let doc = realistic_status_200();
        assert_eq!(doc.terminals.len(), 200);
        assert_eq!(doc.daemon.leftovers.len(), 2);

        // Verify deterministic key and round-trip validity outside timed loops.
        let expected_key = change_key(&doc);
        let sample_encoded = encode_event(&doc);
        let encoded_bytes = sample_encoded.len();
        assert!(encoded_bytes > 0);
        let decoded: Event = serde_json::from_slice(&sample_encoded).expect("valid status event JSON");
        assert_eq!(decoded, Event::Status(Box::new(doc.clone())));

        // 1. change_key(&doc)
        for _ in 0..WARMUP {
            black_box(change_key(black_box(&doc)));
        }
        let mut ck_samples = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            let t0 = Instant::now();
            let k = black_box(change_key(black_box(&doc)));
            ck_samples.push(t0.elapsed().as_nanos() as u64);
            assert_eq!(k, expected_key);
        }
        let ck = summarize_ns(&mut ck_samples);
        let ck_cpu_mean = (ck.mean_us / TICK_US) * 100.0;
        let ck_cpu_p50 = (ck.p50_us / TICK_US) * 100.0;
        let ck_cpu_p95 = (ck.p95_us / TICK_US) * 100.0;

        // 2. encode_event(&doc)
        for _ in 0..WARMUP {
            drop(black_box(encode_event(black_box(&doc))));
        }
        let mut enc_samples = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            let t0 = Instant::now();
            let bytes = black_box(encode_event(black_box(&doc)));
            let len = bytes.len();
            drop(bytes);
            enc_samples.push(t0.elapsed().as_nanos() as u64);
            assert_eq!(len, encoded_bytes);
        }
        let enc = summarize_ns(&mut enc_samples);

        // 3. Combined 250ms tick cost (1 change_key + 10% change rate encode_event)
        let comb_p50_us = ck.p50_us + CHANGE_RATE * enc.p50_us;
        let comb_p95_us = ck.p95_us + CHANGE_RATE * enc.p95_us;
        let comb_mean_us = ck.mean_us + CHANGE_RATE * enc.mean_us;
        let comb_cpu_mean = (comb_mean_us / TICK_US) * 100.0;
        let comb_cpu_p50 = (comb_p50_us / TICK_US) * 100.0;
        let comb_cpu_p95 = (comb_p95_us / TICK_US) * 100.0;

        println!("\n=== Bet B2 baseline: g3d-termd status (200 terminals, {ITERS} iters) ===");
        println!(
            "change_key   : p50={:.1} us  p95={:.1} us  mean={:.1} us  total={:.1} ms  | 4Hz CPU%: mean={:.3}% (p50={:.3}%, p95={:.3}%)",
            ck.p50_us, ck.p95_us, ck.mean_us, ck.total_ms, ck_cpu_mean, ck_cpu_p50, ck_cpu_p95
        );
        println!(
            "encode_event : p50={:.1} us  p95={:.1} us  mean={:.1} us  total={:.1} ms  | size={} B ({:.1} KiB)",
            enc.p50_us,
            enc.p95_us,
            enc.mean_us,
            enc.total_ms,
            encoded_bytes,
            encoded_bytes as f64 / 1024.0
        );
        println!(
            "tick (250ms) : p50={:.1} us  p95={:.1} us  mean={:.1} us  (1*change_key + 10%*encode_event) | 4Hz CPU%: mean={:.3}% (p50={:.3}%, p95={:.3}%)",
            comb_p50_us, comb_p95_us, comb_mean_us, comb_cpu_mean, comb_cpu_p50, comb_cpu_p95
        );
    }

    /// A compact status document with every optional sub-struct populated so field-by-field
    /// mutation tests exercise every struct and enum in `g3d_wire::Status`.
    fn fully_populated_status() -> Status {
        Status {
            at: 1_794_519_127_407,
            daemon: StatusDaemon {
                version: "g3d-termd/0.2.0".into(),
                engine: "libghostty-vt/1.0.1".into(),
                proto: PROTO,
                ns: Some("agents".into()),
                socket: "/run/user/1000/g3d/termd-agents.sock".into(),
                log: "/var/log/g3d/termd-agents.log".into(),
                exiting: false,
                exit_reason: Some("idle".into()),
                instance: "8c1f0e7a9b2d4c55".into(),
                started_at: 1_794_518_713_751,
                connections: 5,
                holder: StatusHolder {
                    pid: 41_190,
                    version: "g3d-termd/0.2.0".into(),
                    hold: g3d_hold::HOLD,
                    rss: Some(3_145_728),
                    upgrades: 1,
                },
                brain: StatusBrain {
                    pid: 41_200,
                    generation: 2,
                    started_at: 1_794_519_100_000,
                    rss: Some(41_943_040),
                    restarts: BrainRestarts { crash: 1, watchdog: 2, upgrade: 3 },
                    last_start: BrainStart {
                        reason: "crash".into(),
                        at: 1_794_519_100_000,
                        exit: Some(ExitStatus { code: Some(139), signal: Some("SEGV".into()) }),
                        failed_at: Some(1_794_519_099_000),
                        restored: RestoredCounts { exact: 4, snapshot: 2, blank: 1 },
                        unseen: 512,
                    },
                },
                snapshots: StatusSnapshots { interval_ms: 2_000, bytes: 1_835_008 },
                env: StatusEnv {
                    source: "systemd-user".into(),
                    config: StatusEnvConfig {
                        path: "/etc/g3d/termd.toml".into(),
                        state: "loaded".into(),
                        error: Some("bad line".into()),
                    },
                    warnings: vec!["warn-a".into(), "warn-b".into()],
                },
                trees: Some(StatusTrees {
                    mode: "cgroup".into(),
                    unit: Some("g3d-termd-agents-41180.service".into()),
                    why: Some("none".into()),
                }),
                leftovers: vec![StatusLeftover {
                    id: "left-1".into(),
                    pid: 41_260,
                    since: 1_794_519_000_000,
                    processes: vec![StatusProc { pid: 41_266, comm: "sleep".into() }],
                }],
                closes: vec![StatusClose {
                    id: "closed-1".into(),
                    at: 1_794_519_050_000,
                    steps: vec![StatusCloseStep {
                        signal: "HUP".into(),
                        procs: vec![StatusProc { pid: 41_270, comm: "bash".into() }],
                    }],
                }],
            },
            terminals: vec![StatusTerminal {
                id: "term-001".into(),
                handle: 7,
                pid: 41_234,
                argv: vec!["/bin/bash".into(), "-l".into()],
                login: true,
                cwd: "/srv/src".into(),
                pwd: Some("/srv/src/app".into()),
                title: "build".into(),
                label: String::new(),
                cols: 120,
                rows: 40,
                alt: false,
                created_at: 1_794_480_000_123,
                seq: 18_211,
                out_bps: 0,
                in_bps: 0,
                last_output_at: Some(1_794_519_127_390),
                flow: "live".into(),
                input_queued: 12,
                scrollback_rows: 1_567,
                memory: TermMemory { resident: 1_986_560, compressed: 65_536 },
                restored: Some("snapshot".into()),
                unseen: Some(64),
                saved_seq: Some(17_904),
                processes: Some(3),
                paste: Some(StatusPaste {
                    conn: 12,
                    since: 1_794_519_120_000,
                    written: 4_096,
                    idle_since: Some(1_794_519_125_000),
                }),
                owner: Some(OwnerInfo { conn: 12, client: "viewer/1.0".into(), transient: false }),
                last_writer: Some(WriterInfo { conn: 12, client: "viewer/1.0".into() }),
                subscribers: vec![StatusSubscriber {
                    conn: 12,
                    client: "viewer/1.0".into(),
                    pid: Some(5_011),
                    role: Role::Own,
                    mode: Mode::Raw,
                    flow: Flow::Block,
                    queued: 4_096,
                    lagging: false,
                    lags: 1,
                    view: 2,
                    viewport: Some(Size { cols: 120, rows: 40 }),
                    suspended: false,
                }],
            }],
            errors: vec![StatusError {
                code: "brain_crash".into(),
                message: "boom".into(),
                first_at: 1_794_519_099_900,
                at: 1_794_519_099_950,
                count: 2,
                id: Some("term-001".into()),
            }],
        }
    }

    #[test]
    fn encode_event_matches_event_status_bytes() {
        let minimal = Status {
            at: 0,
            daemon: StatusDaemon {
                version: "0.1".into(),
                engine: "vt".into(),
                proto: [1, 10],
                ns: None,
                socket: "/tmp/s.sock".into(),
                log: "/tmp/s.log".into(),
                exiting: true,
                exit_reason: None,
                instance: "abcd".into(),
                started_at: 1,
                connections: 0,
                holder: StatusHolder { pid: 1, version: "0.1".into(), hold: [2, 4], rss: None, upgrades: 0 },
                brain: StatusBrain {
                    pid: 2,
                    generation: 1,
                    started_at: 1,
                    rss: None,
                    restarts: BrainRestarts::default(),
                    last_start: BrainStart {
                        reason: "first".into(),
                        at: 1,
                        exit: None,
                        failed_at: None,
                        restored: RestoredCounts::default(),
                        unseen: 0,
                    },
                },
                snapshots: StatusSnapshots { interval_ms: 0, bytes: 0 },
                env: StatusEnv {
                    source: "daemon".into(),
                    config: StatusEnvConfig { path: "/tmp/termd.toml".into(), state: "absent".into(), error: None },
                    warnings: Vec::new(),
                },
                trees: None,
                leftovers: Vec::new(),
                closes: Vec::new(),
            },
            terminals: Vec::new(),
            errors: Vec::new(),
        };

        for (label, doc) in [
            ("minimal", minimal),
            ("fully_populated", fully_populated_status()),
            ("realistic_200", realistic_status_200()),
        ] {
            let expected = serde_json::to_vec(&Event::Status(Box::new(doc.clone()))).expect("event serializes");
            let actual = encode_event(&doc);
            assert_eq!(actual.as_ref(), expected.as_slice(), "encode_event byte mismatch for {label}");
        }
    }

    #[test]
    fn change_key_skips_gauges_and_hashes_all_state_fields() {
        let base = fully_populated_status();
        let base_key = change_key(&base);

        let assert_same = |label: &str, mutate: fn(&mut Status)| {
            let mut d = base.clone();
            mutate(&mut d);
            assert_eq!(change_key(&d), base_key, "gauge mutation `{label}` should not change change_key");
        };
        let assert_diff = |label: &str, mutate: fn(&mut Status)| {
            let mut d = base.clone();
            mutate(&mut d);
            assert_ne!(change_key(&d), base_key, "state mutation `{label}` must change change_key");
        };

        // --- Skipped gauge fields must NOT affect change_key ---
        assert_same("at", |d| d.at += 1);
        assert_same("daemon.holder.rss value", |d| d.daemon.holder.rss = Some(9_999_999));
        assert_same("daemon.holder.rss None", |d| d.daemon.holder.rss = None);
        assert_same("daemon.brain.rss value", |d| d.daemon.brain.rss = Some(9_999_999));
        assert_same("daemon.brain.rss None", |d| d.daemon.brain.rss = None);
        assert_same("daemon.snapshots.bytes", |d| d.daemon.snapshots.bytes += 4096);
        assert_same("daemon.leftovers[].processes cleared", |d| d.daemon.leftovers[0].processes.clear());
        assert_same("daemon.leftovers[].processes pushed", |d| {
            d.daemon.leftovers[0].processes.push(StatusProc { pid: 99_999, comm: "cat".into() });
        });
        assert_same("terminals[].processes value", |d| d.terminals[0].processes = Some(99));
        assert_same("terminals[].processes None", |d| d.terminals[0].processes = None);
        assert_same("terminals[].memory.resident", |d| d.terminals[0].memory.resident += 8192);
        assert_same("terminals[].memory.compressed", |d| d.terminals[0].memory.compressed += 8192);
        assert_same("terminals[].scrollback_rows", |d| d.terminals[0].scrollback_rows += 50);
        assert_same("subscribers[].queued", |d| d.terminals[0].subscribers[0].queued += 16_384);

        // --- Rates: 0 <-> >0 flips change_key, while any two positive values produce the same key ---
        assert_diff("out_bps 0 -> 1", |d| d.terminals[0].out_bps = 1);
        assert_diff("in_bps 0 -> 1", |d| d.terminals[0].in_bps = 1);
        {
            let mut out1 = base.clone();
            out1.terminals[0].out_bps = 1;
            let mut out999 = base.clone();
            out999.terminals[0].out_bps = 999;
            assert_eq!(change_key(&out1), change_key(&out999), "out_bps 1 vs 999 must share change_key");

            let mut in1 = base.clone();
            in1.terminals[0].in_bps = 1;
            let mut in999 = base.clone();
            in999.terminals[0].in_bps = 999;
            assert_eq!(change_key(&in1), change_key(&in999), "in_bps 1 vs 999 must share change_key");
        }

        // --- Every non-gauge field in StatusDaemon ---
        assert_diff("daemon.version", |d| d.daemon.version.push('x'));
        assert_diff("daemon.engine", |d| d.daemon.engine.push('x'));
        assert_diff("daemon.proto[0]", |d| d.daemon.proto[0] += 1);
        assert_diff("daemon.proto[1]", |d| d.daemon.proto[1] += 1);
        assert_diff("daemon.ns None", |d| d.daemon.ns = None);
        assert_diff("daemon.ns value", |d| d.daemon.ns = Some("other".into()));
        assert_diff("daemon.socket", |d| d.daemon.socket.push('x'));
        assert_diff("daemon.log", |d| d.daemon.log.push('x'));
        assert_diff("daemon.exiting", |d| d.daemon.exiting = !d.daemon.exiting);
        assert_diff("daemon.exit_reason None", |d| d.daemon.exit_reason = None);
        assert_diff("daemon.exit_reason value", |d| d.daemon.exit_reason = Some("stop".into()));
        assert_diff("daemon.instance", |d| d.daemon.instance.push('0'));
        assert_diff("daemon.started_at", |d| d.daemon.started_at += 1);
        assert_diff("daemon.connections", |d| d.daemon.connections += 1);

        // StatusHolder
        assert_diff("holder.pid", |d| d.daemon.holder.pid += 1);
        assert_diff("holder.version", |d| d.daemon.holder.version.push('x'));
        assert_diff("holder.hold[0]", |d| d.daemon.holder.hold[0] += 1);
        assert_diff("holder.hold[1]", |d| d.daemon.holder.hold[1] += 1);
        assert_diff("holder.upgrades", |d| d.daemon.holder.upgrades += 1);

        // StatusBrain + BrainRestarts + BrainStart + ExitStatus + RestoredCounts
        assert_diff("brain.pid", |d| d.daemon.brain.pid += 1);
        assert_diff("brain.generation", |d| d.daemon.brain.generation += 1);
        assert_diff("brain.started_at", |d| d.daemon.brain.started_at += 1);
        assert_diff("brain.restarts.crash", |d| d.daemon.brain.restarts.crash += 1);
        assert_diff("brain.restarts.watchdog", |d| d.daemon.brain.restarts.watchdog += 1);
        assert_diff("brain.restarts.upgrade", |d| d.daemon.brain.restarts.upgrade += 1);
        assert_diff("brain.last_start.reason", |d| d.daemon.brain.last_start.reason = "upgrade".into());
        assert_diff("brain.last_start.at", |d| d.daemon.brain.last_start.at += 1);
        assert_diff("brain.last_start.exit None", |d| d.daemon.brain.last_start.exit = None);
        assert_diff("brain.last_start.exit.code", |d| {
            d.daemon.brain.last_start.exit.as_mut().unwrap().code = Some(1);
        });
        assert_diff("brain.last_start.exit.signal", |d| {
            d.daemon.brain.last_start.exit.as_mut().unwrap().signal = Some("ABRT".into());
        });
        assert_diff("brain.last_start.failed_at None", |d| d.daemon.brain.last_start.failed_at = None);
        assert_diff("brain.last_start.failed_at value", |d| d.daemon.brain.last_start.failed_at = Some(1));
        assert_diff("brain.last_start.restored.exact", |d| d.daemon.brain.last_start.restored.exact += 1);
        assert_diff("brain.last_start.restored.snapshot", |d| d.daemon.brain.last_start.restored.snapshot += 1);
        assert_diff("brain.last_start.restored.blank", |d| d.daemon.brain.last_start.restored.blank += 1);
        assert_diff("brain.last_start.unseen", |d| d.daemon.brain.last_start.unseen += 1);

        // StatusSnapshots
        assert_diff("snapshots.interval_ms", |d| d.daemon.snapshots.interval_ms += 1);

        // StatusEnv + StatusEnvConfig
        assert_diff("env.source", |d| d.daemon.env.source = "daemon".into());
        assert_diff("env.config.path", |d| d.daemon.env.config.path.push('x'));
        assert_diff("env.config.state", |d| d.daemon.env.config.state = "error".into());
        assert_diff("env.config.error None", |d| d.daemon.env.config.error = None);
        assert_diff("env.config.error value", |d| d.daemon.env.config.error = Some("other".into()));
        assert_diff("env.warnings content", |d| d.daemon.env.warnings[0].push('x'));
        assert_diff("env.warnings len", |d| d.daemon.env.warnings.push("warn-c".into()));

        // StatusTrees
        assert_diff("trees None", |d| d.daemon.trees = None);
        assert_diff("trees.mode", |d| d.daemon.trees.as_mut().unwrap().mode = "session".into());
        assert_diff("trees.unit None", |d| d.daemon.trees.as_mut().unwrap().unit = None);
        assert_diff("trees.unit value", |d| d.daemon.trees.as_mut().unwrap().unit = Some("other".into()));
        assert_diff("trees.why None", |d| d.daemon.trees.as_mut().unwrap().why = None);
        assert_diff("trees.why value", |d| d.daemon.trees.as_mut().unwrap().why = Some("reason".into()));

        // StatusLeftover (non-gauge fields)
        assert_diff("leftovers len", |d| d.daemon.leftovers.clear());
        assert_diff("leftovers[0].id", |d| d.daemon.leftovers[0].id.push('x'));
        assert_diff("leftovers[0].pid", |d| d.daemon.leftovers[0].pid += 1);
        assert_diff("leftovers[0].since", |d| d.daemon.leftovers[0].since += 1);

        // StatusClose + StatusCloseStep + StatusProc
        assert_diff("closes len", |d| d.daemon.closes.clear());
        assert_diff("closes[0].id", |d| d.daemon.closes[0].id.push('x'));
        assert_diff("closes[0].at", |d| d.daemon.closes[0].at += 1);
        assert_diff("closes[0].steps len", |d| d.daemon.closes[0].steps.clear());
        assert_diff("closes[0].steps[0].signal", |d| d.daemon.closes[0].steps[0].signal = "TERM".into());
        assert_diff("closes[0].steps[0].procs len", |d| d.daemon.closes[0].steps[0].procs.clear());
        assert_diff("closes[0].steps[0].procs[0].pid", |d| d.daemon.closes[0].steps[0].procs[0].pid += 1);
        assert_diff("closes[0].steps[0].procs[0].comm", |d| {
            d.daemon.closes[0].steps[0].procs[0].comm = "zsh".into();
        });

        // --- Every non-gauge field in StatusTerminal ---
        assert_diff("terminals len", |d| d.terminals.clear());
        assert_diff("terminal.id", |d| d.terminals[0].id.push('x'));
        assert_diff("terminal.handle", |d| d.terminals[0].handle += 1);
        assert_diff("terminal.pid", |d| d.terminals[0].pid += 1);
        assert_diff("terminal.argv content", |d| d.terminals[0].argv[0].push('x'));
        assert_diff("terminal.argv len", |d| d.terminals[0].argv.push("-i".into()));
        assert_diff("terminal.login", |d| d.terminals[0].login = !d.terminals[0].login);
        assert_diff("terminal.cwd", |d| d.terminals[0].cwd.push('x'));
        assert_diff("terminal.pwd None", |d| d.terminals[0].pwd = None);
        assert_diff("terminal.pwd value", |d| d.terminals[0].pwd = Some("/srv/other".into()));
        assert_diff("terminal.title", |d| d.terminals[0].title.push('x'));
        assert_diff("terminal.label", |d| d.terminals[0].label.push('x'));
        assert_diff("terminal.cols", |d| d.terminals[0].cols += 1);
        assert_diff("terminal.rows", |d| d.terminals[0].rows += 1);
        assert_diff("terminal.alt", |d| d.terminals[0].alt = !d.terminals[0].alt);
        assert_diff("terminal.created_at", |d| d.terminals[0].created_at += 1);
        assert_diff("terminal.seq", |d| d.terminals[0].seq += 1);
        assert_diff("terminal.last_output_at None", |d| d.terminals[0].last_output_at = None);
        assert_diff("terminal.last_output_at value", |d| d.terminals[0].last_output_at = Some(1));
        assert_diff("terminal.flow", |d| d.terminals[0].flow = "blocked".into());
        assert_diff("terminal.input_queued", |d| d.terminals[0].input_queued += 1);
        assert_diff("terminal.restored None", |d| d.terminals[0].restored = None);
        assert_diff("terminal.restored value", |d| d.terminals[0].restored = Some("exact".into()));
        assert_diff("terminal.unseen None", |d| d.terminals[0].unseen = None);
        assert_diff("terminal.unseen value", |d| d.terminals[0].unseen = Some(128));
        assert_diff("terminal.saved_seq None", |d| d.terminals[0].saved_seq = None);
        assert_diff("terminal.saved_seq value", |d| d.terminals[0].saved_seq = Some(1));

        // StatusPaste
        assert_diff("terminal.paste None", |d| d.terminals[0].paste = None);
        assert_diff("terminal.paste.conn", |d| d.terminals[0].paste.as_mut().unwrap().conn += 1);
        assert_diff("terminal.paste.since", |d| d.terminals[0].paste.as_mut().unwrap().since += 1);
        assert_diff("terminal.paste.written", |d| d.terminals[0].paste.as_mut().unwrap().written += 1);
        assert_diff("terminal.paste.idle_since None", |d| d.terminals[0].paste.as_mut().unwrap().idle_since = None);
        assert_diff("terminal.paste.idle_since value", |d| {
            d.terminals[0].paste.as_mut().unwrap().idle_since = Some(1);
        });

        // OwnerInfo + WriterInfo
        assert_diff("terminal.owner None", |d| d.terminals[0].owner = None);
        assert_diff("terminal.owner.conn", |d| d.terminals[0].owner.as_mut().unwrap().conn += 1);
        assert_diff("terminal.owner.client", |d| d.terminals[0].owner.as_mut().unwrap().client.push('x'));
        assert_diff("terminal.owner.transient", |d| {
            let o = d.terminals[0].owner.as_mut().unwrap();
            o.transient = !o.transient;
        });
        assert_diff("terminal.last_writer None", |d| d.terminals[0].last_writer = None);
        assert_diff("terminal.last_writer.conn", |d| d.terminals[0].last_writer.as_mut().unwrap().conn += 1);
        assert_diff("terminal.last_writer.client", |d| {
            d.terminals[0].last_writer.as_mut().unwrap().client.push('x');
        });

        // StatusSubscriber + Size + Role/Mode/Flow
        assert_diff("subscribers len", |d| d.terminals[0].subscribers.clear());
        assert_diff("sub.conn", |d| d.terminals[0].subscribers[0].conn += 1);
        assert_diff("sub.client", |d| d.terminals[0].subscribers[0].client.push('x'));
        assert_diff("sub.pid None", |d| d.terminals[0].subscribers[0].pid = None);
        assert_diff("sub.pid value", |d| d.terminals[0].subscribers[0].pid = Some(9999));
        assert_diff("sub.role Attach", |d| d.terminals[0].subscribers[0].role = Role::Attach);
        assert_diff("sub.role Watch", |d| d.terminals[0].subscribers[0].role = Role::Watch);
        assert_diff("sub.mode None", |d| d.terminals[0].subscribers[0].mode = Mode::None);
        assert_diff("sub.mode Cells", |d| d.terminals[0].subscribers[0].mode = Mode::Cells);
        assert_diff("sub.flow Lossy", |d| d.terminals[0].subscribers[0].flow = Flow::Lossy);
        assert_diff("sub.lagging", |d| d.terminals[0].subscribers[0].lagging = true);
        assert_diff("sub.lags", |d| d.terminals[0].subscribers[0].lags += 1);
        assert_diff("sub.view", |d| d.terminals[0].subscribers[0].view += 1);
        assert_diff("sub.viewport None", |d| d.terminals[0].subscribers[0].viewport = None);
        assert_diff("sub.viewport.cols", |d| d.terminals[0].subscribers[0].viewport.as_mut().unwrap().cols += 1);
        assert_diff("sub.viewport.rows", |d| d.terminals[0].subscribers[0].viewport.as_mut().unwrap().rows += 1);
        assert_diff("sub.suspended", |d| d.terminals[0].subscribers[0].suspended = true);

        // StatusError
        assert_diff("errors len", |d| d.errors.clear());
        assert_diff("errors[0].code", |d| d.errors[0].code.push('x'));
        assert_diff("errors[0].message", |d| d.errors[0].message.push('x'));
        assert_diff("errors[0].first_at", |d| d.errors[0].first_at += 1);
        assert_diff("errors[0].at", |d| d.errors[0].at += 1);
        assert_diff("errors[0].count", |d| d.errors[0].count += 1);
        assert_diff("errors[0].id None", |d| d.errors[0].id = None);
        assert_diff("errors[0].id value", |d| d.errors[0].id = Some("other".into()));

        // Boundary / Option<String> discriminant checks (prevent concatenation ambiguity).
        {
            let mut a = base.clone();
            a.terminals[0].argv = vec!["ab".into(), "c".into()];
            let mut b = base.clone();
            b.terminals[0].argv = vec!["a".into(), "bc".into()];
            assert_ne!(change_key(&a), change_key(&b), "argv element boundary must be preserved");

            let mut none_pwd = base.clone();
            none_pwd.terminals[0].pwd = None;
            let mut empty_pwd = base.clone();
            empty_pwd.terminals[0].pwd = Some(String::new());
            assert_ne!(change_key(&none_pwd), change_key(&empty_pwd), "None vs Some(\"\") must differ");
        }
    }
}
