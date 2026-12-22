//! One terminal: its PTY, its program and its libghostty `Terminal`, all on one owner
//! thread (DESIGN.md, "Threading"). The socket side talks to it only through `Cmd`s.

use crate::blob;
use crate::env;
use crate::feed::Feed;
use crate::hold::{Exit, Held, Hold, Marks};
use crate::keys::{self, Keyboard};
use crate::mouse::{self, Mouse};
use crate::out::{ConnOut, Kind, SubShared, Wake, lossy_max};
use crate::repaint;
use crate::spawn;
use crate::status::{self, Errors, SubStat, TermStats};
use g3d_wire::frame::{self, REPAINT_FLAG_VIEW, RepaintHead, ty};
use g3d_wire::msg::*;
use libghostty_vt::Terminal;
use libghostty_vt::color::Rgb;
use libghostty_vt::effect::{ClipboardLocation, ClipboardWrite, ClipboardWriteError};
use libghostty_vt::grid_ref::TrackedGridRef;
use libghostty_vt::mode::Mode as VtMode;
use libghostty_vt::point::{Coordinate, Point, Space};
use libghostty_vt::screen::Screen;
use libghostty_vt::terminal::CompressionMode;
use libghostty_vt::terminal::CompressionResult;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fd::OwnedFd;
use rustix::process::Signal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

pub type ConnId = u64;

const READ_CHUNK: usize = 64 * 1024;
/// The most a resize reads ahead of itself (`set_size`): what a PTY can hold several times over.
const PRE_RESIZE_MAX: u64 = 256 * 1024;

/// The ioctl that says how many bytes a read of a PTY master would take now. Linux answers
/// `FIONREAD` on the master. macOS answers it with 0 whatever is queued (measured), which made
/// every read one byte and every OUTPUT frame one byte; its `TIOCOUTQ` on the master gives the
/// slave's output queue, which is exactly what the master reads.
#[cfg(any(target_os = "linux", target_os = "android"))]
const QUEUED: libc::c_ulong = libc::FIONREAD as libc::c_ulong;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const QUEUED: libc::c_ulong = libc::TIOCOUTQ as libc::c_ulong;
const CONTINUATION_MAX: usize = 64 * 1024;
const COMPRESS_IDLE: Duration = Duration::from_secs(30);
/// Maximum number of `sync` requests one connection may have queued behind an open streaming paste
/// on a single terminal (bounds memory when a client pipelines `sync`s while another writer pastes).
const MAX_PENDING_SYNCS_PER_CONN: usize = 64;
/// Maximum clipboard write events buffered during a single `vt_write` chunk (bounds burst floods).
const MAX_CLIPBOARD_EVENTS_PER_READ: usize = 16;
/// Maximum total UTF-8 bytes buffered across `Fx::clipboard` during a single `vt_write` chunk.
const MAX_CLIPBOARD_QUEUE_BYTES: usize = 2 * MAX_CLIPBOARD_BYTES;
/// An `INPUT` of exactly these bytes panics the owner thread, in a build with the `test-hooks`
/// feature (only the tests turn it on) run with `G3D_TERMD_TEST_HOOKS=1`. It exists for the
/// panic-boundary test.
#[cfg(feature = "test-hooks")]
pub const TEST_PANIC_INPUT: &[u8] = b"\x00g3d-termd-test-panic\x00";
/// With test hooks on, an `INPUT` of these bytes stops the brain's heartbeat (the watchdog test).
#[cfg(feature = "test-hooks")]
pub const TEST_WEDGE_INPUT: &[u8] = b"\x00g3d-termd-test-wedge\x00";
/// With test hooks on, a terminal of this id gets no owner thread, as when the brain can't make
/// one (no descriptor for its wake, no thread): its `create` fails after the holder has started
/// its program.
#[cfg(feature = "test-hooks")]
pub const TEST_NO_OWNER_ID: &str = "g3d-termd-test-no-owner";
/// With test hooks on, a terminal of this id is asked of the holder while every descriptor this
/// brain may have is taken, so the PTY the holder hands back has no slot to land in: the kernel
/// closes it as the brain reads the answer.
#[cfg(feature = "test-hooks")]
pub const TEST_FULL_TABLE_ID: &str = "g3d-termd-test-full-table";
/// With test hooks on, a resize to this size fails as one the emulator could not allocate
/// would (libghostty refuses no size a request can ask for but by running out of memory).
#[cfg(feature = "test-hooks")]
pub const TEST_RESIZE_FAILS: (u16, u16) = (4093, 4091);

/// Daemon-wide settings every terminal reads.
pub struct Config {
    /// `None` when the daemon was started on an explicit `--socket`.
    pub ns: Option<String>,
    pub default_scrollback: u64,
    pub max_scrollback: u64,
    /// The test hooks are armed: a `test-hooks` build run with `G3D_TERMD_TEST_HOOKS=1`.
    #[cfg(feature = "test-hooks")]
    pub test_hooks: bool,
    /// Zero: no crash snapshots.
    pub snapshot_interval: Duration,
    pub kill_grace: Duration,
    /// The engine a snapshot restores into: libghostty's version and its snapshot format.
    pub engine: String,
    /// Input a program hasn't read yet, per terminal (`--input-buffer`).
    pub input_max: usize,
    /// A streamed paste whose writer sends no next chunk this long ends (`--paste-timeout-ms`;
    /// zero: never).
    pub paste_timeout: Duration,
    /// What each terminal's program is started as (env.rs).
    pub env: Arc<env::Policy>,
    /// (1.8) A `terminals_follow`er whose unwritten terminal events would pass this many bytes is
    /// lagged (`--terminals-follow-queue`).
    pub terminals_follow_queue: usize,
    /// (1.10) Maximum number of recent terminal closes retained in memory for `WireError.ended`.
    pub ended_ring: usize,
}

struct EndedEntry {
    id: String,
    created_at: u64,
    info: EndedInfo,
}

/// Every live terminal, by id and by handle.
pub struct Registry {
    inner: Mutex<RegInner>,
    pub cfg: Config,
    pub hold: Arc<Hold>,
    pub marks: Arc<Marks>,
    /// Owner threads restored at start wait on this until the holder says `go`.
    go: Arc<(Mutex<bool>, Condvar)>,
    /// An upgrade is cutting: `create` waits it out (`busy`).
    pub upgrading: AtomicBool,
    /// The status document's recent errors.
    pub errors: Arc<Errors>,
    /// (1.8) The set of terminals as `terminals_follow`ers are told it.
    pub feed: Feed,
    /// (1.10) Monotonic watermark for allocating distinct `created_at` values even on sub-ms id reuse.
    next_created_at: AtomicU64,
    /// (1.10) Bounded in-memory close ring mirrored from `hold.welcome.ended` and updated in
    /// `Owner::finish()`, keyed by `(id, created_at)` (oldest first).
    ended: Mutex<VecDeque<EndedEntry>>,
}

struct RegInner {
    by_id: HashMap<String, Arc<TermRef>>,
    by_handle: HashMap<u32, Arc<TermRef>>,
}

impl Registry {
    pub fn new(mut cfg: Config, hold: Arc<Hold>, marks: Arc<Marks>, errors: Arc<Errors>) -> Arc<Self> {
        cfg.ended_ring = cfg.ended_ring.min(g3d_hold::ENDED_RING_MAX);
        let mut max_created = 0u64;
        let mut ended = VecDeque::new();
        for e in &hold.welcome.ended {
            max_created = max_created.max(e.created_at);
            if cfg.ended_ring > 0 && e.created_at > 0 {
                ended.retain(|x: &EndedEntry| !(x.id == e.id && x.created_at == e.created_at));
                ended.push_back(EndedEntry {
                    id: e.id.clone(),
                    created_at: e.created_at,
                    info: EndedInfo { at_ms: e.at_ms, exit: e.exit.clone() },
                });
                while ended.len() > cfg.ended_ring {
                    ended.pop_front();
                }
            }
        }
        Arc::new(Registry {
            errors,
            feed: Feed::new(cfg.terminals_follow_queue),
            inner: Mutex::new(RegInner { by_id: HashMap::new(), by_handle: HashMap::new() }),
            cfg,
            hold,
            marks,
            go: Arc::new((Mutex::new(false), Condvar::new())),
            upgrading: AtomicBool::new(false),
            next_created_at: AtomicU64::new(max_created),
            ended: Mutex::new(ended),
        })
    }

    /// Allocates a strictly monotonic positive `created_at` timestamp (epoch ms, bumped on sub-ms
    /// ties so reused ids within the same millisecond never share a `(id, created_at)` identity).
    pub fn alloc_created_at(&self) -> u64 {
        let now = ms_since_epoch().max(1);
        let mut prev = self.next_created_at.load(SeqCst);
        loop {
            let next = now.max(prev.saturating_add(1));
            match self.next_created_at.compare_exchange_weak(prev, next, SeqCst, SeqCst) {
                Ok(_) => return next,
                Err(cur) => prev = cur,
            }
        }
    }

    /// Records a restored terminal's `created_at` so future allocations stay strictly greater.
    pub fn observe_created_at(&self, v: u64) {
        self.next_created_at.fetch_max(v, SeqCst);
    }

    /// Inserts an ended terminal into the bounded close ring keyed by `(id, created_at)`,
    /// overwriting any existing entry for the same key.
    pub fn record_ended(&self, id: String, created_at: u64, info: EndedInfo) {
        if self.cfg.ended_ring == 0 || created_at == 0 {
            return;
        }
        let mut ring = self.ended.lock().unwrap();
        ring.retain(|e| !(e.id == id && e.created_at == created_at));
        ring.push_back(EndedEntry { id, created_at, info });
        while ring.len() > self.cfg.ended_ring {
            ring.pop_front();
        }
    }

    /// Inserts a placeholder ended entry only when `(id, created_at)` is not already in the ring,
    /// so a brain `finish(None)` placeholder never overwrites an authoritative holder reap that
    /// already arrived via `route_hold_told`.
    pub fn record_ended_if_absent(&self, id: String, created_at: u64, info: EndedInfo) {
        if self.cfg.ended_ring == 0 || created_at == 0 {
            return;
        }
        let mut ring = self.ended.lock().unwrap();
        if ring.iter().any(|e| e.id == id && e.created_at == created_at) {
            return;
        }
        ring.push_back(EndedEntry { id, created_at, info });
        while ring.len() > self.cfg.ended_ring {
            ring.pop_front();
        }
    }

    /// Looks up exact `(id, last_created_at)` in the close ring. Returns `None` when
    /// `last_created_at` is absent/zero or does not match an entry for `id`.
    pub fn lookup_ended(&self, id: &str, last_created_at: Option<u64>) -> Option<EndedInfo> {
        let want = last_created_at.filter(|&v| v > 0)?;
        self.ended.lock().unwrap().iter().rev().find(|e| e.id == id && e.created_at == want).map(|e| e.info.clone())
    }

    /// Lets every restored owner thread start reading its PTY.
    pub fn go(&self) {
        let (m, cv) = &*self.go;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }

    fn wait_go(&self) {
        let (m, cv) = &*self.go;
        let mut g = m.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
    }

    fn insert(&self, t: Arc<TermRef>) {
        let mut g = self.inner.lock().unwrap();
        g.by_id.insert(t.id.clone(), t.clone());
        g.by_handle.insert(t.handle, t);
    }

    pub fn by_id(&self, id: &str) -> Option<Arc<TermRef>> {
        self.inner.lock().unwrap().by_id.get(id).cloned()
    }

    pub fn by_handle(&self, h: u32) -> Option<Arc<TermRef>> {
        self.inner.lock().unwrap().by_handle.get(&h).cloned()
    }

    pub fn all(&self) -> Vec<Arc<TermRef>> {
        let g = self.inner.lock().unwrap();
        let mut v: Vec<_> = g.by_handle.values().cloned().collect();
        v.sort_by_key(|t| t.handle);
        v
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().by_id.len()
    }

    /// (1.13) `set_label`: `t`'s label becomes `label` (already cleaned). The holder keeps it for the
    /// next brain (hold 2.5 `meta`) and followers of the set hear `labeled`, both under the feed's
    /// lock, so the holder's copy and every follower end on the last one set. Whether it changed.
    pub fn set_label(&self, t: &TermRef, label: &str) -> bool {
        self.feed.labeled(t, label, || {
            if self.hold.keeps_meta() {
                self.hold.send(&json!({"m": "meta", "handle": t.handle, "set": {"label": label}}), &[]);
            } else {
                crate::log(&format!(
                    "terminal {}: its label is this brain's only: the holder speaks hold {:?}, before 2.5 \
                     keeps labels (g3d upgrade --holder)",
                    t.id, self.hold.welcome.hold
                ));
            }
        })
    }

    fn remove(&self, t: &TermRef) {
        let mut g = self.inner.lock().unwrap();
        if g.by_handle.get(&t.handle).is_some_and(|x| std::ptr::eq(x.as_ref(), t)) {
            g.by_handle.remove(&t.handle);
            g.by_id.remove(&t.id);
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(ended_ring: usize) -> Arc<Self> {
        let (hold, marks) = Hold::for_test();
        let errors = Arc::new(Errors::new(16));
        let env_policy = Arc::new(env::Policy::new(
            env::SessionSource::Daemon,
            env::Settings {
                scrub: Vec::new(),
                shell: None,
                login_shell: false,
                locale_fill: None,
                login_path: "/usr/bin:/bin".into(),
                config: None,
                term: "xterm-256color".into(),
                socket: "/tmp/test.sock".into(),
                version: "test".into(),
            },
            Duration::from_secs(1),
            Vec::new(),
        ));
        Self::new(
            Config {
                ns: Some("test".into()),
                default_scrollback: 1024,
                max_scrollback: 1024,
                #[cfg(feature = "test-hooks")]
                test_hooks: false,
                snapshot_interval: Duration::ZERO,
                kill_grace: Duration::from_secs(1),
                engine: "test".into(),
                input_max: 4096,
                paste_timeout: Duration::ZERO,
                env: env_policy,
                terminals_follow_queue: 1024,
                ended_ring,
            },
            hold,
            marks,
            errors,
        )
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, t: Arc<TermRef>) {
        self.insert(t);
    }
}

/// The socket side's handle on a terminal.
pub struct TermRef {
    pub id: String,
    pub handle: u32,
    /// Started as a login shell (the `create` reply's `login`).
    pub login: bool,
    /// Its environment as it started, each variable with its source (`env`).
    pub env: Vec<EnvVar>,
    tx: mpsc::Sender<Cmd>,
    wake: Arc<Wake>,
    pub info: Mutex<TermInfo>,
    /// What its owner thread publishes for the status document.
    pub stats: TermStats,
}

impl TermRef {
    /// A terminal with no owner thread behind it, for unit tests of what only reads its name and
    /// its `list` entry.
    #[cfg(test)]
    pub fn for_test(id: &str, handle: u32) -> Arc<Self> {
        Self::for_test_with_rx(id, handle).0
    }

    #[cfg(test)]
    pub fn for_test_with_rx(id: &str, handle: u32) -> (Arc<Self>, mpsc::Receiver<Cmd>) {
        let (tx, rx) = mpsc::channel();
        let tref = Arc::new(TermRef {
            id: id.into(),
            handle,
            login: false,
            env: Vec::new(),
            tx,
            wake: Arc::new(Wake::new().expect("wake fd")),
            info: Mutex::new(TermInfo {
                id: id.into(),
                handle,
                pid: 1,
                argv: vec!["/bin/sh".into()],
                cwd: "/".into(),
                cols: 80,
                rows: 24,
                title: String::new(),
                label: String::new(),
                alt: false,
                seq: 0,
                created_at: 0,
                subscribers: SubscriberCounts::default(),
                owner: None,
            }),
            stats: TermStats::default(),
        });
        (tref, rx)
    }

    /// Posts a command to the owner thread. Fails when the terminal is gone.
    pub fn send(&self, cmd: Cmd) -> Result<(), Cmd> {
        self.tx.send(cmd).map_err(|e| e.0)?;
        self.wake.wake();
        Ok(())
    }

    /// Wakes the owner thread without queueing a command (used by `FRAME_ACK` frames).
    pub fn wake(&self) {
        self.wake.wake();
    }
}

/// A request for the owner thread. It answers `req` on `out` itself (so a reply and the
/// frames it causes are queued in order) and then completes `done` with success.
pub struct Cmd {
    pub conn: ConnId,
    pub out: Arc<ConnOut>,
    pub req: u64,
    pub op: TermOp,
    pub done: Option<oneshot::Sender<bool>>,
}

pub enum TermOp {
    Subscribe {
        sub: Box<Subscribe>,
        client: String,
        /// (1.10, feature `suspend`) Connection-wide suspend flag inherited from `Conn`.
        conn_suspended: bool,
        /// (1.15/1.16) Shared accumulating `FRAME_ACK` counter (`Some` for `Mode::Cells`, `None` otherwise).
        frame_acks: Option<Arc<AtomicU32>>,
    },
    Unsubscribe,
    Take(Box<Take>),
    /// (1.9) Demote owner in place to `attach` (`lossy`), restoring `restore` or `pre_lease_size`.
    Release {
        restore: Option<Size>,
    },
    /// (1.9) Advisory per-subscriber viewport dimensions (never resizes).
    Viewport {
        cols: u16,
        rows: u16,
    },
    /// (1.9) Input-ordered barrier returning the terminal's current `seq`.
    Sync,
    /// (1.10, feature `suspend`) Per-handle suspend/unsuspend (replies to `req`).
    Suspend {
        suspended: bool,
    },
    /// (1.10, feature `suspend`) Connection-wide suspend/unsuspend fan-out (`all: true`;
    /// server awaits `done` across handles and sends the single reply).
    SuspendConn {
        suspended: bool,
    },
    /// (1.15, feature `pace`) Per-handle leading-edge `pace_hz` update (replies to `req`).
    SetPace {
        hz: u16,
    },
    /// (1.15, feature `pace`) Connection-wide leading-edge `pace_hz` fan-out (`all: true`;
    /// server awaits `done` across handles and sends the single reply).
    SetPaceConn {
        hz: u16,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Repaint {
        history_rows: u32,
    },
    View {
        delta: Option<i64>,
        live: bool,
    },
    Capture(Capture),
    Input(Vec<u8>),
    /// (1.2) A key event, encoded here against the terminal's live modes.
    Key(Box<keys::Spec>),
    /// (1.4) A pointer event, encoded here against the terminal's live mouse modes.
    Mouse(Box<mouse::Spec>),
    /// (1.2) A paste, framed here per the program's bracketed-paste mode; (1.5) one chunk of it,
    /// with `more` on all but the last.
    Paste {
        text: String,
        allow_unsafe: bool,
        more: bool,
    },
    /// `kill` (with a reply) or part of `stop` (`reply: false`).
    Kill {
        signal: Signal,
        reply: bool,
    },
    /// The connection closed: drop its subscription.
    Detach,
    /// The holder reaped the program.
    Exited(Exit),
    /// (hold 2.3) The holder's word on a screen this thread sent it to save at `seq`: kept, or
    /// lost for want of a descriptor.
    Saved {
        seq: u64,
        kept: bool,
    },
    /// An upgrade's cut: stop reading the PTY and hand the terminal over in a blob, made a
    /// libghostty snapshot when the candidate's engine is ours, else a VT repaint.
    Cut {
        snapshot: bool,
    },
    /// The upgrade failed: read again.
    Resume,
}

/// A 128-bit random lowercase hex token for transient leases, without consuming a file descriptor.
fn random_lease_token() -> String {
    let mut b = [0u8; 16];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut off = 0;
        while off < b.len() {
            // SAFETY: valid slice pointer and remaining length.
            let n = unsafe { libc::getrandom(b[off..].as_mut_ptr().cast(), b.len() - off, 0) };
            if n > 0 {
                off += n as usize;
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            } else {
                if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
                    let _ = std::io::Read::read_exact(&mut f, &mut b[off..]);
                }
                break;
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // SAFETY: valid buffer pointer and length.
        unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ms_since_epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn parse_hex(s: &str) -> Option<Rgb> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(Rgb { r: (v >> 16) as u8, g: (v >> 8) as u8, b: v as u8 })
}

pub fn valid_size(cols: u16, rows: u16) -> bool {
    (1..=4096).contains(&cols) && (1..=4096).contains(&rows)
}

/// What `create` asked for, its sizes and colours validated. The program, its environment and
/// its directory are composed by env.rs when the terminal starts.
pub struct CreateSpec {
    pub id: String,
    pub argv: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Option<BTreeMap<String, Option<String>>>,
    /// The caller's environment; `None`: the creator has none (the session's is the base).
    pub env_base: Option<BTreeMap<String, String>>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback: u64,
    pub colors: Colors,
    pub cell_px: [u32; 2],
    /// (1.13) Its label from the start, cleaned (`""`: none).
    pub label: String,
}

impl CreateSpec {
    pub fn from_request(c: Create, cfg: &Config) -> Result<Self, WireError> {
        g3d::paths::validate_name("id", &c.id).map_err(|m| WireError::new(code::BAD_REQUEST, m))?;
        if !valid_size(c.cols, c.rows) {
            return Err(WireError::new(code::BAD_REQUEST, "cols and rows must be 1 to 4096"));
        }
        if c.argv.as_ref().is_some_and(Vec::is_empty) {
            return Err(WireError::new(code::BAD_REQUEST, "argv is empty"));
        }
        if let Some(e) = &c.env {
            env::check_request_env(e)?;
        }
        if let Some(b) = &c.env_base {
            env::check_base_env(b)?;
        }
        let colors = c.colors.unwrap_or_default();
        for v in [&colors.fg, &colors.bg, &colors.cursor].into_iter().flatten() {
            if parse_hex(v).is_none() {
                return Err(WireError::new(code::BAD_REQUEST, format!("colour {v:?} is not #rrggbb")));
            }
        }
        let cell_px = c.cell_px.unwrap_or([8, 16]);
        if cell_px[0] == 0 || cell_px[1] == 0 {
            return Err(WireError::new(code::BAD_REQUEST, "cell_px must be positive"));
        }
        Ok(CreateSpec {
            id: c.id,
            argv: c.argv,
            cwd: c.cwd,
            env: c.env,
            env_base: c.env_base,
            cols: c.cols,
            rows: c.rows,
            scrollback: c.scrollback_bytes.unwrap_or(cfg.default_scrollback).min(cfg.max_scrollback),
            colors,
            cell_px,
            label: c.label.as_deref().map(g3d_wire::sanitize_label).unwrap_or_default(),
        })
    }
}

/// What a terminal was created with, kept by the holder for the next brain (opaque to it).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meta {
    /// What runs: the resolved path, then the arguments.
    pub argv: Vec<String>,
    pub cwd: String,
    /// Started as a login shell.
    #[serde(default)]
    pub login: bool,
    /// Its `TERM`, which its emulator's terminfo answers match.
    #[serde(default = "default_term")]
    pub term: String,
    #[serde(default)]
    pub created_at: u64,
    pub scrollback: u64,
    pub colors: Colors,
    pub cell_px: [u32; 2],
    /// Its environment as it started, each variable with its source (what `env` answers). Empty
    /// in a record an older brain wrote.
    #[serde(default)]
    pub env: Vec<EnvVar>,
    /// (1.13) Its label as `set_label` last left it (`""`: none). The holder keeps the newest
    /// (hold 2.5 `meta`), so it comes back with the terminal at the next brain's start.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

fn default_term() -> String {
    "xterm-256color".into()
}

/// How an owner thread gets its terminal.
enum Init {
    /// `create`: the holder has just started the program.
    New { cols: u16, rows: u16 },
    /// A brain start: the holder's terminal and its stored blobs (newest first).
    Restore { blobs: Vec<OwnedFd>, exit: Option<Exit> },
}

/// How a terminal came back at this brain's start (DESIGN.md "Screens after a crash").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restored {
    /// Its newest blob is at the high-water mark: nothing was lost (an upgrade's handoff, or a
    /// crash while the terminal was quiet since its last snapshot).
    Exact,
    /// From a snapshot, with `unseen` bytes the crashed brain read and never saved.
    Snapshot,
    /// No usable blob: the program's own redraw is all there is.
    Blank,
}

/// Starts a terminal: env.rs composes what runs (reading the session's environment now), the
/// holder starts the program, then a new owner thread adopts its PTY.
pub async fn create(reg: &Arc<Registry>, spec: CreateSpec) -> Result<(Arc<TermRef>, u32), WireError> {
    let policy = reg.cfg.env.clone();
    let (id, argv, cwd, envs, base) =
        (spec.id.clone(), spec.argv.clone(), spec.cwd.clone(), spec.env.clone(), spec.env_base.clone());
    let plan = tokio::task::spawn_blocking(move || {
        policy.plan(&env::Request {
            id: &id,
            argv: argv.as_deref(),
            cwd: cwd.as_deref(),
            env: envs.as_ref(),
            base: base.as_ref(),
        })
    })
    .await
    .map_err(|e| WireError::new(code::SPAWN_FAILED, format!("composing the environment: {e}")))??;
    let meta = Meta {
        argv: plan.shown.clone(),
        cwd: plan.cwd.clone(),
        login: plan.login,
        term: reg.cfg.env.settings.term.clone(),
        created_at: reg.alloc_created_at(),
        scrollback: spec.scrollback,
        colors: spec.colors.clone(),
        cell_px: spec.cell_px,
        env: plan.tagged.clone(),
        label: spec.label.clone(),
    };
    let req = json!({"id": spec.id, "path": plan.path, "argv": plan.argv, "env": plan.env, "cwd": plan.cwd,
        "cols": spec.cols, "rows": spec.rows, "meta": meta});
    #[cfg(feature = "test-hooks")]
    let full_table: Vec<rustix::fd::OwnedFd> = if reg.cfg.test_hooks && spec.id == TEST_FULL_TABLE_ID {
        use rustix::fs::{Mode, OFlags, open};
        std::iter::from_fn(|| open("/dev/null", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()).collect()
    } else {
        Vec::new()
    };
    let spawned = reg.hold.spawn(req).await;
    #[cfg(feature = "test-hooks")]
    drop(full_table);
    let (handle, slot, pid, master) =
        spawned.map_err(|e| WireError::new(code::SPAWN_FAILED, format!("start {:?}: {e}", plan.shown)))?;
    reg.marks.set(slot, 0);
    let held = Held {
        handle,
        slot,
        id: spec.id.clone(),
        pid,
        meta: serde_json::Value::Null,
        exit: None,
        master,
        blobs: vec![],
    };
    let init = Init::New { cols: spec.cols, rows: spec.rows };
    let (tref, started) = start_owner(reg, held, meta, init, false)?;
    match started.await {
        Ok(Ok(_)) => Ok((tref, pid)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(WireError::new(code::SPAWN_FAILED, "owner thread died while starting")),
    }
}

/// A brain start: an owner thread per terminal the holder keeps, each restoring its screen from
/// its newest usable blob. They wait for [`Registry::go`] before reading. Returns each
/// terminal's id, how it came back and its unseen byte count.
pub fn restore(reg: &Arc<Registry>, held: Vec<Held>) -> Vec<(String, RestoreResult)> {
    let mut waits = Vec::new();
    for mut h in held {
        let id = h.id.clone();
        let mut meta: Meta = match serde_json::from_value(h.meta.clone()) {
            Ok(m) => m,
            Err(e) => {
                crate::log(&format!("terminal {id}: the holder's record is unreadable ({e}); hanging it up"));
                hang_up(reg, h.handle);
                continue;
            }
        };
        if meta.created_at == 0 {
            meta.created_at = reg.alloc_created_at();
        } else {
            reg.observe_created_at(meta.created_at);
        }
        let exit = h.exit;
        // Moved, not duplicated: a brain restoring many terminals near its open-file limit has
        // no descriptors to spend on second copies of their saved screens.
        let init = Init::Restore { blobs: std::mem::take(&mut h.blobs), exit };
        match start_owner(reg, h, meta, init, true) {
            Ok((_, rx)) => waits.push((id, rx)),
            Err(e) => waits.push((id, {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(Err(e));
                rx
            })),
        }
    }
    waits
        .into_iter()
        .map(|(id, rx)| {
            let r = rx
                .blocking_recv()
                .unwrap_or_else(|_| Err(WireError::new(code::PANIC, "owner thread died while restoring")));
            (id, r)
        })
        .collect()
}

/// How a terminal came back and its unseen byte count, or why it could not.
pub type RestoreResult = Result<(Restored, u64), WireError>;

type Started = oneshot::Receiver<RestoreResult>;

fn start_owner(
    reg: &Arc<Registry>,
    held: Held,
    meta: Meta,
    init: Init,
    wait_go: bool,
) -> Result<(Arc<TermRef>, Started), WireError> {
    // From here the holder holds the terminal's program: a failure to give it an owner thread ends
    // it (`hang_up`), as an owner thread that can't start ends its own.
    let (id, handle) = (held.id.clone(), held.handle);
    let no_owner = |what: &str, e: &dyn std::fmt::Display| {
        crate::log(&format!("terminal {id}: {what}: {e}; hanging up its program"));
        hang_up(reg, handle);
        WireError::new(code::SPAWN_FAILED, format!("{what}: {e}; its program was hung up"))
    };
    let wake = {
        let _allocating = crate::fds::allocating();
        Wake::new()
    };
    #[cfg(feature = "test-hooks")]
    let wake =
        if reg.cfg.test_hooks && id == TEST_NO_OWNER_ID { Err(std::io::Error::other("test hook")) } else { wake };
    let wake = Arc::new(wake.map_err(|e| no_owner("wake fd", &e))?);
    let (tx, rx) = mpsc::channel();
    let tref = Arc::new(TermRef {
        id: held.id.clone(),
        handle: held.handle,
        login: meta.login,
        env: meta.env.clone(),
        tx,
        wake: wake.clone(),
        info: Mutex::new(TermInfo {
            id: held.id.clone(),
            handle: held.handle,
            pid: held.pid,
            argv: meta.argv.clone(),
            cwd: meta.cwd.clone(),
            cols: 0,
            rows: 0,
            title: String::new(),
            label: meta.label.clone(),
            alt: false,
            seq: 0,
            created_at: meta.created_at,
            subscribers: SubscriberCounts::default(),
            owner: None,
        }),
        // Not known until its owner thread has restored it (or started it fresh).
        stats: TermStats { saved_seq: AtomicU64::new(u64::MAX), ..TermStats::default() },
    });
    reg.insert(tref.clone());
    let (started_tx, started_rx) = oneshot::channel();
    let reg2 = reg.clone();
    let tref2 = tref.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("term:{}", held.id))
        .spawn(move || owner_thread(reg2, tref2, rx, wake, held, meta, init, wait_go, started_tx));
    if let Err(e) = spawned {
        reg.remove(&tref);
        return Err(no_owner("owner thread", &e));
    }
    Ok((tref, started_rx))
}

/// Ends a terminal this brain can't serve: its program is hung up and the holder's hold on it
/// released. Left held with no owner thread it would run on in no list, and come back as a
/// terminal nobody created at the next brain's start.
fn hang_up(reg: &Registry, handle: u32) {
    reg.hold.send(&json!({"m": "kill", "handle": handle, "signal": libc::SIGHUP}), &[]);
    reg.hold.send(&json!({"m": "release", "handle": handle}), &[]);
}

/// What libghostty's effect callbacks leave for the owner thread to act on after a write.
#[derive(Default)]
struct Fx {
    replies: RefCell<Vec<u8>>,
    title: Cell<bool>,
    bells: Cell<u32>,
    pwd: Cell<bool>,
    reset: Cell<bool>,
    /// True only while at least one unsuspended `Mode::Cells` subscriber is attached.
    emit_clipboard: Cell<bool>,
    /// (1.12, feature `clipboard`) Bounded `(selection, text)` clipboard writes captured during
    /// `vt_write` and emitted as `Event::Clipboard` to unsuspended `Mode::Cells` subscribers.
    clipboard: RefCell<VecDeque<(String, String)>>,
    /// Total UTF-8 bytes currently held in `clipboard`.
    clipboard_bytes: Cell<usize>,
    /// cols, rows, cell width px, cell height px.
    size: Cell<(u16, u16, u32, u32)>,
}

/// Legacy / one-shot emulator effects returned by `apply_effects` to emit after `OUTPUT`.
struct LegacyEffects {
    title: Option<String>,
    bell: bool,
    pwd: Option<String>,
    modes: Option<Modes>,
    clipboard: Vec<(String, String)>,
}

fn clipboard_location_str(loc: ClipboardLocation) -> &'static str {
    match loc {
        ClipboardLocation::Standard => "c",
        ClipboardLocation::Primary => "p",
        ClipboardLocation::Selection => "s",
    }
}

/// Validates a native `libghostty-vt` clipboard write callback (OSC 52 / OSC 1337 / OSC 5522)
/// without allocating: empty `contents` is an explicit clear (`""`), otherwise the first
/// `text/plain` representation must be valid UTF-8 of at most [`MAX_CLIPBOARD_BYTES`] bytes.
fn extract_clipboard_write<'t>(write: &ClipboardWrite<'t>) -> Result<(&'static str, &'t str), ClipboardWriteError> {
    let selection = clipboard_location_str(write.location());
    let mut contents = write.contents();
    if contents.len() == 0 {
        return Ok((selection, ""));
    }
    let plain = contents.find(|c| {
        c.mime == b"text/plain"
            || c.mime.eq_ignore_ascii_case(b"text/plain;charset=utf-8")
            || c.mime.eq_ignore_ascii_case(b"text/plain; charset=utf-8")
    });
    let Some(entry) = plain else {
        return Err(ClipboardWriteError::Unsupported);
    };
    if entry.data.len() > MAX_CLIPBOARD_BYTES {
        return Err(ClipboardWriteError::InvalidData);
    }
    let text = std::str::from_utf8(entry.data).map_err(|_| ClipboardWriteError::InvalidData)?;
    Ok((selection, text))
}

fn handle_clipboard_write(fx: &Fx, write: ClipboardWrite<'_>) {
    if !fx.emit_clipboard.get() {
        write.reply(Err(ClipboardWriteError::Unsupported), false);
        return;
    }
    let res = extract_clipboard_write(&write);
    if let Ok((selection, text)) = &res
        && let Ok(mut q) = fx.clipboard.try_borrow_mut()
    {
        let mut total = fx.clipboard_bytes.get();
        while q.len() >= MAX_CLIPBOARD_EVENTS_PER_READ
            || (!q.is_empty() && total.saturating_add(text.len()) > MAX_CLIPBOARD_QUEUE_BYTES)
        {
            if let Some((_, old)) = q.pop_front() {
                total = total.saturating_sub(old.len());
            }
        }
        total = total.saturating_add(text.len());
        q.push_back(((*selection).to_owned(), (*text).to_owned()));
        fx.clipboard_bytes.set(total);
    }
    write.reply(res.map(|_| ()), false);
}

/// A resize `set_size` made, for `announce_size` to tell the subscribers.
struct Resized {
    cols: u16,
    rows: u16,
    /// It grew a primary screen that had scrollback: history rows came back onto the screen.
    pulled_scrollback: bool,
}

struct ViewState {
    anchor: TrackedGridRef,
}

/// How a lagging lossy subscriber's dropped-byte count is tracked until its queue drains.
#[derive(Debug, Clone, Copy)]
enum LagState {
    /// `Mode::Raw` / `Mode::None`: `seq` where delivery stopped (`lag_dropped` reports
    /// `self.seq - from` for live raw subscribers, 0 for `Mode::None` / scrolled-back views).
    Raw(u64),
    /// `Mode::Cells`: exact wire bytes of dropped `CELLS` (`Kind::Data`) frames (`0` when only
    /// events overflowed the queue; window-held program output is never counted as dropped).
    Cells(u64),
}

struct Sub {
    conn: ConnId,
    client: String,
    out: Arc<ConnOut>,
    shared: Arc<SubShared>,
    role: Role,
    mode: Mode,
    flow: Flow,
    /// The flow it asked for at subscribe; an owner's flow is this, else `block`.
    want_flow: Option<Flow>,
    /// (1.9) Advisory viewer size from `viewport` or `subscribe.viewport`; never resizes.
    viewport: Option<Size>,
    view: Option<ViewState>,
    /// Where its stream stands after the last data frame queued for it.
    sent_end: u64,
    /// Lagging (lossy only): dropped tracking state. Resynced once its queue drains.
    lag: Option<LagState>,
    /// (1.9, feature `mouse_grab`) Per-connection mouse encoder (keeps this connection's own
    /// `last_cell` deduplication state so two pointers don't clobber each other).
    mouse: Option<Mouse>,
    /// (1.10, feature `state_table`) Opted into atomic `EVENT state` snapshots (replaces legacy
    /// `owner`, `role`, `size`, `writer`, `modes`, `title`, and `pwd` events).
    state_events: bool,
    /// (1.10, feature `suspend`) Per-handle suspend flag (`Op::Suspend { handle }` / `subscribe.suspended`).
    handle_suspended: bool,
    /// (1.10, feature `suspend`) Connection-wide suspend flag (`Op::Suspend { all: true }`), orthogonal
    /// to `handle_suspended` (`is_suspended = handle_suspended || conn_suspended`).
    conn_suspended: bool,
    /// (1.10, feature `suspend`) Largest `history_rows` requested via `subscribe { suspended: true,
    /// history_rows }` or `repaint { history_rows }` while suspended; applied to the live `REPAINT`
    /// emitted on unsuspend and cleared afterward.
    pending_history_rows: u32,
    /// (1.11, feature `cells`) Last `CELLS` `frame_id` queued for a live `Mode::Cells` subscriber
    /// (`0` when not yet synced, lagging, suspended, or viewing scrollback; next live frame must be `FULL`).
    cells_frame_id: u64,
    /// (1.14) Per-subscriber screen baseline for independent delta encoding against `Owner::cells`.
    cells_baseline: crate::cells::CellsBaseline,
    /// (1.15/1.16) IO-level in-flight sliding window (`0..=CELLS_INFLIGHT_WINDOW`, W = 3) for a
    /// live `Mode::Cells` subscriber: starts at `CELLS_INFLIGHT_WINDOW` at subscribe, unsuspend,
    /// and ahead of a lag-resync `FULL`; decremented via `saturating_sub(1)` on every live
    /// non-`VIEW` `CELLS` frame sent (including forced `FULL`s); incremented by `count` capped at
    /// `CELLS_INFLIGHT_WINDOW` on `FRAME_ACK(count)`; `VIEW` replies leave it unchanged.
    cells_inflight_window: u16,
    /// (1.15/1.16) Socket-accumulated `FRAME_ACK` counter (`Some` for `Mode::Cells`), drained by
    /// the owner thread via `swap(0, AcqRel)` in `drain_frame_acks`, `apply_suspend`, and
    /// `resync_drained`.
    cells_frame_acks: Option<Arc<AtomicU32>>,
    /// (1.15) Per-subscriber leading-edge continuous token bucket (`CELLS_BURST = 3.0`, refills
    /// at `pace_hz` capped at `3.0`, deducts `1.0` floored at `0.0` on live non-`VIEW` `CELLS`).
    cells_pace: PaceBucket,
    /// (1.15) Set when a `CELLS` frame exceeded `max_frame` or failed to encode so `Owner::run`
    /// does not spin re-encoding an unchanged screen until new PTY output or resize arrives.
    cells_drop_hold: bool,
    /// (1.14) Last `Owner::cells_sync_epoch` delivered to this subscriber on a live `CELLS` frame
    /// (persists across `cells_baseline.reset()` on resize/repaint/suspend/lag/view; `USES_SYNC`
    /// is set iff `self.cells_sync_epoch != owner.cells_sync_epoch`).
    cells_sync_epoch: u64,
}

impl Sub {
    fn is_suspended(&self) -> bool {
        self.handle_suspended || self.conn_suspended
    }
}

/// Effective flow control for a subscription: `Mode::Cells` is always latest-wins (`Flow::Lossy`)
/// regardless of role, and suspended / non-owner subscriptions are always lossy.
fn effective_flow(mode: Mode, role: Role, want_flow: Option<Flow>, suspended: bool) -> Flow {
    if suspended || mode == Mode::Cells || role != Role::Own { Flow::Lossy } else { want_flow.unwrap_or(Flow::Block) }
}

/// (1.9, feature `mouse_grab`) Timerless pointer drag grab: tracks the connection holding one or
/// more non-wheel mouse buttons while mouse tracking is active, so disconnect/takeover/cut can
/// synthesize clean button releases at `last_pos`.
struct MouseGrab {
    conn: ConnId,
    held_buttons: Vec<libghostty_vt::mouse::Button>,
    last_pos: (f64, f64),
}

/// (1.9, feature `mouse_grab`) Buttons termd already released on `conn`'s behalf at an upgrade
/// cut. If the upgrade fails (`TermOp::Resume`), `conn`'s later held-button `move` and matching
/// `release` requests are dropped (`written: 0`) until `conn`'s next press (or until those
/// buttons are released, `conn` leaves, or mouse tracking resets).
struct CutReleased {
    conn: ConnId,
    buttons: Vec<libghostty_vt::mouse::Button>,
}

/// (1.9) Active timerless transient ownership lease on this terminal.
struct ActiveLease {
    token: String,
    owner: ConnId,
    pre_lease_size: (u16, u16),
    prior_owner: Option<ConnId>,
    generation: u64,
}

/// (1.9) Inert, non-owning recall record saved when a transient lessee leaves via `unsubscribe`
/// or EOF (`Detach`). Scoped to `generation`; cleared on explicit take/resize/release/close/cut.
struct LastLease {
    token: String,
    pre_lease_size: (u16, u16),
    prior_owner: Option<ConnId>,
    generation: u64,
    /// The prior owner automatically reinstated when this lease ended on leave, if any.
    reinstated_owner: Option<ConnId>,
}

struct Owner {
    reg: Arc<Registry>,
    tref: Arc<TermRef>,
    wake: Arc<Wake>,
    rx: mpsc::Receiver<Cmd>,
    term: Terminal<'static, 'static>,
    /// Its key encoder (libghostty's, made on first use): `key` ops.
    keyboard: Option<Keyboard>,
    fx: Rc<Fx>,
    master: Option<OwnedFd>,
    slot: u32,
    /// The program's end, once the holder has reaped it.
    exit: Option<Exit>,
    seq: u64,
    subs: Vec<Sub>,
    input: Vec<u8>,
    modes: Modes,
    title: String,
    pwd: String,
    eof: bool,
    last_output: Instant,
    compress_pending: bool,
    /// The `seq` of the newest snapshot handed to the holder, and when.
    snap_seq: u64,
    last_snap: Instant,
    /// The `seq` of the newest one the holder is known to keep (`u64::MAX`: none yet): where a
    /// crash now would bring the terminal back to, and the status document's `saved_seq`.
    kept_seq: u64,
    /// Screens sent to a holder that says what became of each (hold 2.3) and has not yet:
    /// `(seq, bytes)`.
    unconfirmed: VecDeque<(u64, u64)>,
    /// An upgrade's cut: the PTY is not read and nothing changes until `Resume`.
    cut: bool,
    /// `kill` was asked at this time; `finish` follows the holder's `exited`.
    killing: Option<Instant>,
    /// Set by `kill_all` (`reply: false`) when the namespace itself is ending, so `finish` still
    /// runs during an upgrade cut without letting a user `kill` bypass `self.cut`.
    leaving_kill: bool,
    kill_replies: Vec<(Arc<ConnOut>, u64)>,
    pending_done: Vec<oneshot::Sender<bool>>,
    /// Set when the terminal is finished: the thread exits after this iteration.
    done: bool,
    /// The flow last published for the status document, and when its gauges were last sampled.
    flow_shown: &'static str,
    sampled: Option<Instant>,
    /// The sizes of the newest two blobs the holder keeps for it, newest first.
    snap_sizes: [u64; 2],
    /// A paste in progress (PROTOCOL.md "`paste`", `more`): one writer's at a time.
    pasting: Option<Pasting>,
    /// Writers whose paste ended under them (a refused chunk, an upgrade's cut): their later
    /// chunks are refused with this code and reason, writing nothing, until their last one.
    paste_over: Vec<(ConnId, &'static str, String)>,
    /// (1.9) Active transient lease, present iff the current owner is a transient lessee.
    lease: Option<ActiveLease>,
    /// (1.9) Inert recall token from the last transient lease ended by `unsubscribe`/EOF.
    /// Invariant: never `Some` while `lease` is `Some`.
    last_lease: Option<LastLease>,
    /// (1.9, feature `writer_meta`) Most recent interactive writer still subscribed.
    last_writer: Option<WriterInfo>,
    /// (1.9, feature `mouse_grab`) Active pointer grab while mouse tracking is enabled.
    mouse_grab: Option<MouseGrab>,
    /// (1.9, feature `mouse_grab`) Connections whose held buttons were synthesized-released at a
    /// cut, remembered across a failed upgrade (`TermOp::Resume`).
    cut_released: Vec<CutReleased>,
    /// (1.9, feature `mouse_grab`) Output scanner catching DECRST of mouse tracking modes even
    /// when disabled and re-enabled within one PTY read.
    mouse_reset: mouse::MouseResetScanner,
    /// (1.9) Per-terminal monotonic ownership sequence, starting at 1 per brain and incremented
    /// once on every observable ownership transition before the reply or `EVENT owner` reporting it.
    owner_seq: u64,
    /// Terminal identity timestamp (`Meta.created_at`).
    created_at: u64,
    /// (1.10, feature `state_table`) Per-terminal monotonic state version starting at 1 per brain,
    /// incremented once per state transition (non-dense for any given subscriber because `you`-only
    /// changes emit only to the affected subscriber).
    state_ver: u64,
    /// (1.11, feature `cells`) Lazy `RenderState` and row-identity tracker, allocated on first
    /// `Mode::Cells` subscription so terminals with only `raw`/`none` subscribers pay zero overhead.
    cells: Option<crate::cells::CellsTracker>,
    /// (1.11, feature `cells`) Set when PTY bytes were fed into `self.term` and have not yet been
    /// flushed to live `Mode::Cells` subscribers.
    cells_dirty: bool,
    /// (1.11, feature `cells`) Rate-limits repeated encode or `max_frame` overflow diagnostics;
    /// cleared on the next successful `CELLS` frame.
    cells_error_logged: bool,
    /// (1.14) When `DECSET 2026` (`VtMode::SYNC_OUTPUT`) became active for holding paced `CELLS`
    /// frames (`None` when inactive or once the 1 s safety bound already fired for this epoch).
    cells_sync_since: Option<Instant>,
    /// (1.14) True once the 1 s DEC 2026 safety bound fired while `VtMode::SYNC_OUTPUT` stayed on;
    /// cleared when `VtMode::SYNC_OUTPUT` turns off.
    cells_sync_released: bool,
    /// (1.14) Monotonic per-terminal count of observed `DECSET 2026` openings (bumped on each
    /// open via `MouseResetScanner` or a `false -> true` edge in `observe_sync_output`). A live
    /// `CELLS` frame carries `cells_flags::USES_SYNC` iff `sub.cells_sync_epoch != cells_sync_epoch`.
    cells_sync_epoch: u64,
    /// (1.14) Last observed `VtMode::SYNC_OUTPUT` state so `observe_sync_output` only bumps
    /// `cells_sync_epoch` on a `false -> true` edge (not repeatedly while stuck open).
    cells_sync_was_on: bool,
}

/// A paste streaming into the program, chunk by chunk, under the input buffer's flow control.
struct Pasting {
    conn: ConnId,
    /// When its first chunk came (ms since the epoch).
    since: u64,
    stream: crate::paste::Stream,
    /// Since when termd has answered its last chunk and waits for the writer's next (and the same
    /// in ms since the epoch, for the status document): the paste timeout's clock.
    idle: Option<(Instant, u64)>,
    /// A chunk whose bytes wait for room in the input buffer, answered once they fit.
    waiting: Option<Waiting>,
    /// Input (and `sync` barriers ordered behind it) from anyone since the paste began: it
    /// follows the paste into the PTY in arrival order.
    held: VecDeque<HeldItem>,
    /// Total bytes across `HeldItem::Bytes` in `held`.
    held_bytes: usize,
}

enum HeldItem {
    Bytes { conn: ConnId, bytes: Vec<u8> },
    Sync(PendingSync),
}

struct PendingSync {
    conn: ConnId,
    out: Arc<ConnOut>,
    req: u64,
}

impl Pasting {
    fn push_held_bytes(&mut self, conn: ConnId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.held_bytes += bytes.len();
        if let Some(HeldItem::Bytes { conn: c, bytes: buf }) = self.held.back_mut()
            && *c == conn
        {
            buf.extend_from_slice(bytes);
        } else {
            self.held.push_back(HeldItem::Bytes { conn, bytes: bytes.to_vec() });
        }
    }

    fn has_held_for(&self, conn: ConnId) -> bool {
        self.held.iter().any(|it| matches!(it, HeldItem::Bytes { conn: c, .. } if *c == conn))
    }

    fn pending_syncs_for(&self, conn: ConnId) -> usize {
        let in_waiting = self.waiting.as_ref().map_or(0, |w| w.syncs.iter().filter(|s| s.conn == conn).count());
        let in_held = self.held.iter().filter(|it| matches!(it, HeldItem::Sync(s) if s.conn == conn)).count();
        in_waiting + in_held
    }
}

struct Waiting {
    bytes: Vec<u8>,
    last: bool,
    out: Arc<ConnOut>,
    req: u64,
    done: Option<oneshot::Sender<bool>>,
    /// (1.9) `sync`s sent by the paster behind this stalled chunk (when it has no held input ahead
    /// of them), answered right after this chunk enters the input queue.
    syncs: Vec<PendingSync>,
}

/// Replies deferred by `take_ended_paste` until `Unsubscribe` / `Detach` finishes removing the
/// subscriber and restoring any transient lease.
struct EndedPaste {
    waiting: Option<(Waiting, String)>,
    dropped_syncs: Vec<PendingSync>,
    other_syncs: Vec<PendingSync>,
}

/// Replies deferred by `take_cut_paste` until `TermOp::Cut` finishes mouse/lease cleanup and sets
/// `self.cut = true`.
struct CutPaste {
    waiting: Option<(Waiting, String)>,
    syncs: Vec<PendingSync>,
}

/// How often an owner thread samples its terminal's gauges (scrollback rows, memory) for the
/// status document: on its own loop, which wakes at least this often anyway.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// (1.14) Upper bound on holding paced `CELLS` frames while `DECSET 2026` (`SYNC_OUTPUT`) is on,
/// so a program that forgets `?2026l` cannot freeze a viewer forever.
const CELLS_SYNC_HOLD_MAX: Duration = Duration::from_secs(1);

/// (1.15) Burst capacity for the per-`Sub` leading-edge `pace_hz` token bucket.
const CELLS_BURST: f64 = 3.0;

/// Minimum `poll()` wait for `cells_pace_due` (sub-ms on Linux `ppoll`, 1 ms on macOS `poll`).
#[cfg(any(target_os = "linux", target_os = "android"))]
const PACE_POLL_MIN: Duration = Duration::from_micros(50);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const PACE_POLL_MIN: Duration = Duration::from_millis(1);

/// (1.15, feature `pace`) Validates `pace_hz` (`1..=1000`; `0` directs callers to `suspend`).
pub(crate) fn validate_pace_hz(hz: u16) -> Result<u16, &'static str> {
    if hz == 0 {
        Err("pace_hz must be 1..=1000 (use suspend for 0 Hz)")
    } else if hz > MAX_PACE_HZ {
        Err("pace_hz must be 1..=1000")
    } else {
        Ok(hz)
    }
}

/// (1.15/1.16) Saturating atomic add for `SubEntry.frame_acks`; returns `true` iff the previous
/// count was `0` (so the socket wakes the terminal's owner thread on the `0 -> >0` edge only).
pub(crate) fn add_frame_ack(counter: &AtomicU32, count: u16) -> bool {
    let count = u32::from(count);
    let mut cur = counter.load(Acquire);
    loop {
        let next = cur.saturating_add(count);
        match counter.compare_exchange_weak(cur, next, AcqRel, Acquire) {
            Ok(prev) => return prev == 0,
            Err(actual) => cur = actual,
        }
    }
}

/// (1.15/1.16) Applies a drained `AtomicU32` `FRAME_ACK` count to `cells_inflight_window`, capped
/// at `CELLS_INFLIGHT_WINDOW`.
fn apply_inflight_window(window: u16, acked: u32) -> u16 {
    let count = u16::try_from(acked).unwrap_or(u16::MAX);
    window.saturating_add(count).min(CELLS_INFLIGHT_WINDOW)
}

/// (1.15) Leading-edge continuous token bucket per `Mode::Cells` subscription: starts full at
/// `CELLS_BURST` (`3.0`), refills continuously at `hz` tokens/sec capped at `CELLS_BURST`, and
/// deducts `1.0` floored at `0.0` on every live non-`VIEW` `CELLS` frame sent.
#[derive(Clone, Debug)]
struct PaceBucket {
    hz: u16,
    tokens: f64,
    last_refill: Instant,
}

impl PaceBucket {
    fn new(hz: u16, now: Instant) -> Self {
        debug_assert!((MIN_PACE_HZ..=MAX_PACE_HZ).contains(&hz));
        Self { hz, tokens: CELLS_BURST, last_refill: now }
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_refill);
        if !dt.is_zero() {
            self.tokens = (self.tokens + dt.as_secs_f64() * f64::from(self.hz)).min(CELLS_BURST);
            self.last_refill = now;
        }
    }

    fn tokens_at(&self, now: Instant) -> f64 {
        let dt = now.saturating_duration_since(self.last_refill);
        if dt.is_zero() { self.tokens } else { (self.tokens + dt.as_secs_f64() * f64::from(self.hz)).min(CELLS_BURST) }
    }

    fn is_ready(&self, now: Instant) -> bool {
        self.tokens_at(now) >= 1.0
    }

    /// Refills to `now`, then deducts `1.0` token floored at `0.0`.
    fn consume_one(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    /// Refills to `now` at the previous rate, then updates `hz`.
    fn set_hz(&mut self, hz: u16, now: Instant) {
        debug_assert!((MIN_PACE_HZ..=MAX_PACE_HZ).contains(&hz));
        self.refill(now);
        self.hz = hz;
    }

    /// Resets bucket to full (`CELLS_BURST`) at `now`.
    fn reset(&mut self, now: Instant) {
        self.tokens = CELLS_BURST;
        self.last_refill = now;
    }

    /// Returns `Some(wait)` iff `tokens_at(now) < 1.0`, rounded up to whole nanoseconds so that
    /// `tokens_at(now + wait) >= 1.0` holds despite IEEE-754 rounding.
    fn due_in(&self, now: Instant) -> Option<Duration> {
        let dt0 = now.saturating_duration_since(self.last_refill);
        let rate = f64::from(self.hz);
        let cur = (self.tokens + dt0.as_secs_f64() * rate).min(CELLS_BURST);
        if cur >= 1.0 {
            return None;
        }
        let needed = 1.0 - cur;
        let mut ns = ((needed / rate) * 1_000_000_000.0).ceil() as u64;
        if ns == 0 {
            ns = 1;
        }
        while self.tokens + (dt0 + Duration::from_nanos(ns)).as_secs_f64() * rate < 1.0 {
            ns = ns.saturating_add(1);
        }
        Some(Duration::from_nanos(ns))
    }
}

fn fd_len(fd: &OwnedFd) -> u64 {
    rustix::fs::fstat(fd).map_or(0, |st| st.st_size as u64)
}

/// Builds a terminal's emulator settings and effect callbacks (new and restored alike).
fn configure(
    term: &mut Terminal<'static, 'static>,
    fx: &Rc<Fx>,
    meta: &Meta,
    cols: u16,
    rows: u16,
    fresh: bool,
) -> Result<(), String> {
    let e = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");
    fx.size.set((cols, rows, meta.cell_px[0], meta.cell_px[1]));
    let c = &meta.colors;
    let fg = c.fg.as_deref().and_then(parse_hex).unwrap_or(Rgb { r: 0xcc, g: 0xcc, b: 0xcc });
    let bg = c.bg.as_deref().and_then(parse_hex).unwrap_or(Rgb { r: 0x10, g: 0x12, b: 0x14 });
    let cursor = c.cursor.as_deref().and_then(parse_hex).unwrap_or(fg);
    if fresh {
        term.set_continuation_max_bytes(CONTINUATION_MAX).map_err(|x| e("continuation", &x))?;
    }
    term.set_scrollback_max_bytes(Some(meta.scrollback as usize))
        .and_then(|t| t.set_default_fg_color(Some(fg)))
        .and_then(|t| t.set_default_bg_color(Some(bg)))
        .and_then(|t| t.set_default_cursor_color(Some(cursor)))
        .and_then(|t| t.set_terminfo_name(&meta.term))
        .and_then(|t| t.set_title_report_enabled(false))
        .and_then(|t| t.set_kitty_image_storage_limit(0))
        .and_then(|t| t.set_clipboard_write_max_bytes(Some(MAX_CLIPBOARD_BYTES)))
        .map_err(|x| e("terminal options", &x))?;
    term.resize(cols, rows, meta.cell_px[0], meta.cell_px[1]).map_err(|x| e("terminal size", &x))?;
    let f = fx.clone();
    term.on_pty_write(move |_, d| f.replies.borrow_mut().extend_from_slice(d)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_title_changed(move |_| f.title.set(true)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_bell(move |_| f.bells.set(f.bells.get() + 1)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_pwd_changed(move |_| f.pwd.set(true)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_reset(move |_| f.reset.set(true)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_clipboard_write(move |_, write| handle_clipboard_write(&f, write)).map_err(|x| e("callback", &x))?;
    let f = fx.clone();
    term.on_size(move |_| {
        let (c, r, w, h) = f.size.get();
        Some(libghostty_vt::report::SizeReportSize { rows: r, columns: c, cell_width: w, cell_height: h })
    })
    .map_err(|x| e("callback", &x))?;
    term.on_xtversion(|_| Some(concat!("g3d-termd ", env!("CARGO_PKG_VERSION")))).map_err(|x| e("callback", &x))?;
    Ok(())
}

/// The newest usable blob as an emulator: a snapshot of our own engine decoded, or a VT repaint
/// replayed into a fresh terminal. Returns the terminal, the blob's seq, and its pending input
/// when it is an upgrade's handoff.
fn from_blobs(
    reg: &Registry,
    id: &str,
    fx: &Rc<Fx>,
    meta: &Meta,
    blobs: &[OwnedFd],
    cols: u16,
    rows: u16,
) -> Option<(Terminal<'static, 'static>, u64, bool, Vec<u8>)> {
    for (i, fd) in blobs.iter().enumerate() {
        let b = match blob::read(fd) {
            Ok(b) => b,
            Err(e) => {
                crate::log(&format!("terminal {id}: blob {i} unusable: {e}"));
                continue;
            }
        };
        if b.id != id {
            crate::log(&format!("terminal {id}: blob {i} is {:?}'s; skipped", b.id));
            continue;
        }
        let term = match b.kind {
            blob::KIND_SNAPSHOT if b.engine == reg.cfg.engine => {
                let decoded = libghostty_vt::snapshot::Decoder::new_buf(&b.payload).and_then(|mut d| {
                    d.set_retain_continuation(true)?.set_max_continuation_bytes(CONTINUATION_MAX)?;
                    d.decode()
                });
                match decoded {
                    Ok(mut t) => match configure(&mut t, fx, meta, cols, rows, false) {
                        Ok(()) => t,
                        Err(e) => {
                            crate::log(&format!("terminal {id}: restored snapshot: {e}"));
                            continue;
                        }
                    },
                    Err(e) => {
                        crate::log(&format!("terminal {id}: snapshot {i} did not decode: {e}"));
                        continue;
                    }
                }
            }
            blob::KIND_SNAPSHOT => {
                crate::log(&format!(
                    "terminal {id}: snapshot {i} is from {:?}, not {:?}; skipped",
                    b.engine, reg.cfg.engine
                ));
                continue;
            }
            _ => {
                let Ok(mut t) = Terminal::new(cols, rows) else { continue };
                if configure(&mut t, fx, meta, cols, rows, true).is_err() {
                    continue;
                }
                t.vt_write(&b.payload);
                // The repaint's own answers to queries are not the program's.
                fx.replies.borrow_mut().clear();
                t
            }
        };
        return Some((term, b.seq, b.handoff, b.input));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn owner_thread(
    reg: Arc<Registry>,
    tref: Arc<TermRef>,
    rx: mpsc::Receiver<Cmd>,
    wake: Arc<Wake>,
    held: Held,
    meta: Meta,
    init: Init,
    wait_go: bool,
    started: oneshot::Sender<Result<(Restored, u64), WireError>>,
) {
    let (handle, pid) = (held.handle, held.pid);
    let setup = catch_unwind(AssertUnwindSafe(|| Owner::new(reg.clone(), tref.clone(), rx, wake, held, &meta, init)));
    let (mut owner, restored, unseen) = match setup {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            crate::log(&format!("terminal {}: {e}; hanging up its program", tref.id));
            hang_up(&reg, handle);
            reg.remove(&tref);
            let _ = started.send(Err(e));
            return;
        }
        Err(_) => {
            hang_up(&reg, handle);
            reg.remove(&tref);
            let _ = started.send(Err(WireError::new(code::SPAWN_FAILED, "panic while starting the terminal")));
            return;
        }
    };
    // The terminal serves from here: followers of the set hear of it before anything else about it
    // (and a connection that created it, before its `create` reply).
    reg.feed.created(&tref);
    if wait_go {
        let _ = started.send(Ok((restored, unseen)));
        reg.wait_go();
        if restored != Restored::Exact {
            owner.nudge();
        }
    } else {
        crate::log(&format!(
            "terminal {} (handle {handle}) started: pid {pid}, {}{} in {}",
            tref.id,
            meta.argv.join(" "),
            if meta.login { " (login shell)" } else { "" },
            meta.cwd
        ));
        let _ = started.send(Ok((restored, unseen)));
    }
    let run = catch_unwind(AssertUnwindSafe(|| owner.run()));
    if let Err(p) = run {
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "?".into());
        crate::log(&format!("terminal {} owner thread panicked: {msg}; closing it, other terminals carry on", tref.id));
        reg.errors.record(code::PANIC, Some(&tref.id), format!("termd's thread for it failed ({msg}); it was closed"));
        owner.abandon();
    }
}

impl Owner {
    fn new(
        reg: Arc<Registry>,
        tref: Arc<TermRef>,
        rx: mpsc::Receiver<Cmd>,
        wake: Arc<Wake>,
        held: Held,
        meta: &Meta,
        init: Init,
    ) -> Result<(Self, Restored, u64), WireError> {
        let fail = |what: &str, e: &dyn std::fmt::Display| WireError::new(code::SPAWN_FAILED, format!("{what}: {e}"));
        rustix::fs::fcntl_setfl(&held.master, rustix::fs::OFlags::NONBLOCK).map_err(|e| fail("master fd", &e))?;
        let fx = Rc::new(Fx::default());
        let hw = reg.marks.get(held.slot);
        let mut snap_sizes = [0u64; 2];
        if let Init::Restore { blobs, .. } = &init {
            for (k, b) in blobs.iter().take(2).enumerate() {
                snap_sizes[k] = fd_len(b);
            }
        }
        let fresh = matches!(init, Init::New { .. });
        let (term, seq, restored, unseen, input, exit) = match init {
            Init::New { cols, rows } => {
                let mut t = Terminal::new(cols, rows).map_err(|e| fail("terminal", &e))?;
                configure(&mut t, &fx, meta, cols, rows, true).map_err(|e| fail("terminal", &e))?;
                (t, 0, Restored::Blank, 0, Vec::new(), None)
            }
            Init::Restore { blobs, exit } => {
                // The kernel's size is the truth: the last brain may have died mid-resize.
                let ws = rustix::termios::tcgetwinsize(&held.master).map_err(|e| fail("window size", &e))?;
                let (cols, rows) = (ws.ws_col.max(1), ws.ws_row.max(1));
                match from_blobs(&reg, &held.id, &fx, meta, &blobs, cols, rows) {
                    Some((t, bseq, handoff, input)) => {
                        let unseen = hw.saturating_sub(bseq);
                        let exact = unseen == 0;
                        // Input is at most once: only an exact handoff's pending input is the
                        // program's still.
                        let input = if exact && handoff { input } else { Vec::new() };
                        if !exact {
                            crate::log(&format!(
                                "terminal {}: restored from a snapshot at seq {bseq}; the last brain read to seq {hw}: {unseen} B unseen",
                                held.id
                            ));
                        }
                        (t, hw.max(bseq), if exact { Restored::Exact } else { Restored::Snapshot }, unseen, input, exit)
                    }
                    None => {
                        crate::log(&format!("terminal {}: no usable snapshot; blank from seq {hw}", held.id));
                        let mut t = Terminal::new(cols, rows).map_err(|e| fail("terminal", &e))?;
                        configure(&mut t, &fx, meta, cols, rows, true).map_err(|e| fail("terminal", &e))?;
                        (t, hw, Restored::Blank, hw, Vec::new(), exit)
                    }
                }
            }
        };
        reg.marks.set(held.slot, seq);
        let title = repaint::clean_title(term.title().unwrap_or(b""));
        let pwd = String::from_utf8_lossy(term.pwd().unwrap_or(b"")).into_owned();
        let mut o = Owner {
            reg,
            tref,
            wake,
            rx,
            term,
            keyboard: None,
            fx,
            master: Some(held.master),
            slot: held.slot,
            exit,
            seq,
            subs: Vec::new(),
            input,
            modes: Modes::default(),
            title,
            pwd,
            eof: false,
            last_output: Instant::now(),
            compress_pending: restored != Restored::Blank,
            // What a restore from an old snapshot (or a blank one) shows is not saved anywhere at
            // this seq: save it at the next interval even if the terminal stays quiet, or every
            // later crash restores the same stale snapshot and reports the same loss again.
            snap_seq: if fresh || restored == Restored::Exact { seq } else { u64::MAX },
            last_snap: Instant::now(),
            kept_seq: if fresh || restored == Restored::Exact { seq } else { u64::MAX },
            unconfirmed: VecDeque::new(),
            cut: false,
            killing: None,
            leaving_kill: false,
            kill_replies: Vec::new(),
            pending_done: Vec::new(),
            done: false,
            flow_shown: "",
            sampled: None,
            snap_sizes,
            pasting: None,
            paste_over: Vec::new(),
            lease: None,
            last_lease: None,
            last_writer: None,
            mouse_grab: None,
            cut_released: Vec::new(),
            mouse_reset: mouse::MouseResetScanner::new(),
            owner_seq: 1,
            created_at: meta.created_at,
            state_ver: 1,
            cells: None,
            cells_dirty: false,
            cells_error_logged: false,
            cells_sync_since: None,
            cells_sync_released: false,
            cells_sync_epoch: 0,
            cells_sync_was_on: false,
        };
        o.modes = o.current_modes();
        o.sync_mouse_reset_scanner();
        if o.term.mode(VtMode::SYNC_OUTPUT).unwrap_or(false) {
            o.cells_sync_epoch = 1;
            o.cells_sync_was_on = true;
        }
        {
            let st = &o.tref.stats;
            st.snapshot_bytes.store(snap_sizes.iter().sum(), SeqCst);
            st.saved_seq.store(o.kept_seq, SeqCst);
            let mut slow = st.slow.lock().unwrap();
            slow.pwd.clone_from(&o.pwd);
            slow.unseen = unseen;
            slow.restored = (!fresh).then_some(match restored {
                Restored::Exact => "exact",
                Restored::Snapshot => "snapshot",
                Restored::Blank => "blank",
            });
        }
        o.publish_flow();
        o.sample();
        let (cols, rows) = o.cols_rows();
        {
            let mut info = o.tref.info.lock().unwrap();
            info.cols = cols;
            info.rows = rows;
            info.seq = o.seq;
            info.alt = o.modes.alt;
            info.title.clone_from(&o.title);
        }
        Ok((o, restored, unseen))
    }

    /// After a crash restore: `SIGWINCH` to the PTY's foreground group, so a full-screen program
    /// redraws everything and a shell its prompt (dtach's `winch`, shpool's `simple`).
    fn nudge(&self) {
        if let Some(fg) = self.master.as_ref().and_then(|m| rustix::termios::tcgetpgrp(m).ok()) {
            let _ = rustix::process::kill_process_group(fg, Signal::WINCH);
        }
    }

    /// Hands the holder a crash snapshot (or, `handoff`, an upgrade's blob) at the current seq.
    fn save(&mut self, kind: u8, handoff: bool) -> Result<(), String> {
        let raw = match kind {
            blob::KIND_SNAPSHOT => self
                .term
                .encode_snapshot_alloc(None)
                .map_err(|e| format!("snapshot: {e}"))?
                .map(|b| b.to_vec())
                .unwrap_or_default(),
            _ => repaint::live(&mut self.term, u32::MAX),
        };
        let input = if handoff { self.input.as_slice() } else { &[] };
        let fd = blob::write(kind, handoff, self.seq, &self.reg.cfg.engine, &self.tref.id, &raw, input)
            .map_err(|e| format!("blob: {e}"))?;
        let size = fd_len(&fd);
        self.reg
            .hold
            .send(&json!({"m": "snapshot", "handle": self.tref.handle, "seq": self.seq, "handoff": handoff}), &[fd]);
        self.snap_seq = self.seq;
        self.last_snap = Instant::now();
        if self.reg.hold.confirms_saves() {
            // The holder says what became of it (`Saved`); until then the terminal is saved
            // where it was. A holder with no descriptor to spare keeps the screen it had.
            self.unconfirmed.push_back((self.seq, size));
        } else {
            self.saved(self.seq, size);
        }
        Ok(())
    }

    /// The holder keeps the screen saved at `seq`: a crash now restores the terminal there.
    fn saved(&mut self, seq: u64, size: u64) {
        self.snap_sizes = [size, self.snap_sizes[0]];
        self.tref.stats.snapshot_bytes.store(self.snap_sizes.iter().sum(), SeqCst);
        self.kept_seq = seq;
        self.tref.stats.saved_seq.store(seq, SeqCst);
    }

    /// The holder's word on the screen sent at `seq` (hold 2.3).
    fn confirmed(&mut self, seq: u64, kept: bool) {
        let Some(at) = self.unconfirmed.iter().position(|(s, _)| *s == seq) else { return };
        let (_, size) = self.unconfirmed.remove(at).expect("in range");
        if kept {
            return self.saved(seq, size);
        }
        // Not saved: this seq is due again at the next interval, and the status document goes on
        // saying where a crash would really restore to.
        if self.snap_seq == seq {
            self.snap_seq = self.kept_seq;
        }
        let was = match self.kept_seq {
            u64::MAX => "it has none of this terminal's".to_owned(),
            k => format!("it keeps the one at seq {k}"),
        };
        let message = format!(
            "its screen at seq {seq} could not be saved: the holder has no descriptor left for it ({was}); \
             a crash now restores from there"
        );
        crate::log(&format!("terminal {}: {message}", self.tref.id));
        self.reg.errors.record("unsaved", Some(&self.tref.id), message);
    }

    fn cols_rows(&self) -> (u16, u16) {
        let (c, r, _, _) = self.fx.size.get();
        (c, r)
    }

    fn reading(&self) -> bool {
        !self.eof
            && !self.cut
            && self.master.is_some()
            && !self.subs.iter().any(|s| s.flow == Flow::Block && s.shared.paused.load(SeqCst))
    }

    fn snapshot_due(&self) -> Option<Duration> {
        let every = self.reg.cfg.snapshot_interval;
        if every.is_zero() || self.cut || self.killing.is_some() || self.seq == self.snap_seq || self.master.is_none() {
            return None;
        }
        Some(every.saturating_sub(self.last_snap.elapsed()))
    }

    /// Safety cap for holding paced `CELLS` frames during an active `DECSET 2026` episode.
    /// Returns `None` only when armed under `test-hooks` with `G3D_TERMD_TEST_SYNC_HOLD_MS=never`
    /// (or `none`) so tests verifying hold behavior never race a wall-clock deadline.
    fn cells_sync_hold_max(&self) -> Option<Duration> {
        #[cfg(feature = "test-hooks")]
        if self.reg.cfg.test_hooks
            && let Ok(val) = std::env::var("G3D_TERMD_TEST_SYNC_HOLD_MS")
        {
            if matches!(val.as_str(), "never" | "none") {
                return None;
            }
            if let Ok(ms) = val.parse::<u64>() {
                return Some(Duration::from_millis(ms));
            }
        }
        Some(CELLS_SYNC_HOLD_MAX)
    }

    /// Current clock for `PaceBucket` pacing: `Instant::now()`, or under `test-hooks` with
    /// `G3D_TERMD_TEST_PACE_OFFSET_FILE` a fixed instant plus the file's milliseconds. That one
    /// moves only when a test moves it, so a busy machine can't pay out tokens in between.
    fn pace_now(&self) -> Instant {
        #[cfg(feature = "test-hooks")]
        if self.reg.cfg.test_hooks
            && let Ok(p) = std::env::var("G3D_TERMD_TEST_PACE_OFFSET_FILE")
            && let Ok(s) = std::fs::read_to_string(&p)
            && let Ok(ms) = s.trim().parse::<u64>()
        {
            static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            return *START.get_or_init(Instant::now) + Duration::from_millis(ms);
        }
        Instant::now()
    }

    /// Absorbs pending socket-accumulated `FRAME_ACK` counts into per-subscriber
    /// `cells_inflight_window` (capped at `CELLS_INFLIGHT_WINDOW`). Returns `true` if at least one
    /// unsuspended cells subscriber received an ack.
    fn drain_frame_acks(&mut self) -> bool {
        let mut acked = false;
        for s in &mut self.subs {
            if let Some(counter) = &s.cells_frame_acks
                && counter.load(Acquire) != 0
            {
                let count = counter.swap(0, AcqRel);
                if count > 0 && !s.is_suspended() {
                    s.cells_inflight_window = apply_inflight_window(s.cells_inflight_window, count);
                    acked = true;
                }
            }
        }
        acked
    }

    fn cells_sub_has_pending(&self, s: &Sub) -> bool {
        if s.cells_drop_hold {
            return false;
        }
        self.cells_dirty
            || s.cells_sync_epoch != self.cells_sync_epoch
            || self.cells.as_ref().is_none_or(|t| t.has_pending_for(&s.cells_baseline))
    }

    /// True when at least one unsuspended live non-lagging `Mode::Cells` subscriber has pending
    /// screen changes, open sliding-window room (`cells_inflight_window > 0`), and a full pace
    /// token (`pace_tokens >= 1.0`).
    fn has_ready_paced_cells(&self, now: Instant) -> bool {
        if self.cut {
            return false;
        }
        self.subs.iter().any(|s| {
            s.mode == Mode::Cells
                && s.view.is_none()
                && !s.is_suspended()
                && s.lag.is_none()
                && s.cells_inflight_window > 0
                && s.cells_pace.is_ready(now)
                && self.cells_sub_has_pending(s)
        })
    }

    /// Earliest token-bucket deadline across unsuspended live non-lagging `Mode::Cells`
    /// subscribers with `has_pending && cells_inflight_window > 0 && pace_tokens < 1.0`, while
    /// `DECSET 2026` is not holding. Returns `None` when idle or window-stalled -> 0 idle wakeups.
    fn cells_pace_due(&mut self, now: Instant) -> Option<Duration> {
        if self.cut {
            return None;
        }
        let mut earliest: Option<Duration> = None;
        for s in &self.subs {
            if s.mode == Mode::Cells
                && s.view.is_none()
                && !s.is_suspended()
                && s.lag.is_none()
                && s.cells_inflight_window > 0
                && self.cells_sub_has_pending(s)
                && let Some(d) = s.cells_pace.due_in(now)
            {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(d),
                    None => d,
                });
            }
        }
        let due = earliest?;
        if self.observe_sync_output() {
            return None;
        }
        Some(due)
    }

    /// Single state-transition writer for `DECSET 2026` (`SYNC_OUTPUT`) hold tracking: observes
    /// the emulator's mode now and returns `true` while paced `CELLS` frames should be held
    /// (active episode still within its safety bound). Once the bound expires, marks
    /// `cells_sync_released = true` for the remainder of the episode (until `SYNC_OUTPUT` clears).
    fn observe_sync_output(&mut self) -> bool {
        if !self.term.mode(VtMode::SYNC_OUTPUT).unwrap_or(false) {
            self.cells_sync_since = None;
            self.cells_sync_released = false;
            self.cells_sync_was_on = false;
            return false;
        }
        if !self.cells_sync_was_on {
            self.cells_sync_was_on = true;
            self.cells_sync_epoch = self.cells_sync_epoch.saturating_add(1);
        }
        if self.cells_sync_released {
            return false;
        }
        let since = *self.cells_sync_since.get_or_insert_with(Instant::now);
        if let Some(max) = self.cells_sync_hold_max()
            && since.elapsed() >= max
        {
            self.cells_sync_released = true;
            self.cells_sync_since = None;
            return false;
        }
        true
    }

    /// Remaining hold time for a `DECSET 2026` (`SYNC_OUTPUT`) frame while at least one windowed
    /// live cells subscriber has pending screen changes waiting on it.
    fn cells_sync_due(&self) -> Option<Duration> {
        if self.cut || self.cells_sync_released {
            return None;
        }
        let max = self.cells_sync_hold_max()?;
        let since = self.cells_sync_since?;
        let waiting = self.subs.iter().any(|s| {
            s.mode == Mode::Cells
                && s.view.is_none()
                && !s.is_suspended()
                && s.lag.is_none()
                && s.cells_inflight_window > 0
                && self.cells_sub_has_pending(s)
        });
        waiting.then(|| max.saturating_sub(since.elapsed()))
    }

    fn run(&mut self) {
        let mut buf = vec![0u8; READ_CHUNK];
        while !self.done {
            // Drain acks before EVERY command so a forced FULL (Resize, Take/Release resize,
            // owner Subscribe with size, Unsuspend) consumes a prior ack instead of leaving it
            // pending for an unpaced follow-up frame (N1); pre-flush only ahead of non-excluded
            // commands, and flush any remaining pending acks/due frames once the batch finishes (R1).
            let mut ack_pending = self.drain_frame_acks();
            while let Ok(cmd) = self.rx.try_recv() {
                ack_pending |= self.drain_frame_acks();
                let excluded = matches!(
                    cmd.op,
                    TermOp::Resize { .. }
                        | TermOp::Cut { .. }
                        | TermOp::Suspend { .. }
                        | TermOp::SuspendConn { .. }
                        | TermOp::Unsubscribe
                        | TermOp::Detach
                        | TermOp::Take(_)
                        | TermOp::Release { .. }
                        | TermOp::Subscribe { .. }
                );
                if !excluded && !self.cut && (ack_pending || self.has_ready_paced_cells(self.pace_now())) {
                    self.flush_cells(false);
                    ack_pending = false;
                }
                self.handle(cmd);
                if self.done {
                    return;
                }
            }
            ack_pending |= self.drain_frame_acks();
            if !self.cut && (ack_pending || self.has_ready_paced_cells(self.pace_now())) {
                self.flush_cells(false);
            }
            self.resync_drained();
            if let Some(e) = self.exit
                && (!self.cut || self.leaving_kill)
            {
                // The program exited. Take what it left in the PTY, flush any pending final
                // screen regardless of window/pace/DEC-2026, then close.
                while !self.eof && !self.cut && self.read_once(&mut buf) == Some(true) {}
                self.flush_cells(true);
                self.finish(Some(e));
                return;
            }
            if let Some(at) = self.killing
                && (!self.cut || self.leaving_kill)
                && at.elapsed() > self.reg.cfg.kill_grace + Duration::from_secs(3)
            {
                crate::log(&format!(
                    "terminal {}: the holder never reported the program's end; closing it",
                    self.tref.id
                ));
                self.flush_cells(true);
                self.finish(None);
                return;
            }
            // Drain any freshly arrived FRAME_ACKs and flush any ready paced cells before
            // sleeping in poll(). Share one `pace_now` snapshot across `has_ready_paced_cells`
            // and `cells_pace_due` so a token crossing `1.0` between the two checks can never
            // drop `cells_pace_due` to `None` and fall back to the 500 ms idle poll timeout.
            if !self.cut && self.drain_frame_acks() {
                self.flush_cells(false);
            }
            let pace_now = self.pace_now();
            if !self.cut && self.has_ready_paced_cells(pace_now) {
                self.flush_cells(false);
            }
            let reading = self.reading();
            let want_write = !self.input.is_empty() && !self.eof && self.master.is_some();
            let mut timeout = Duration::from_millis(500);
            if self.eof {
                timeout = Duration::from_millis(50);
            }
            if self.compress_pending {
                let idle = self.last_output.elapsed();
                timeout = timeout.min(COMPRESS_IDLE.saturating_sub(idle).max(Duration::from_millis(10)));
            }
            if let Some(d) = self.snapshot_due() {
                timeout = timeout.min(d.max(Duration::from_millis(1)));
            }
            if let Some(d) = self.paste_due() {
                timeout = timeout.min(d.max(Duration::from_millis(1)));
            }
            if let Some(d) = self.cells_sync_due() {
                timeout = timeout.min(d.max(Duration::from_millis(1)));
            }
            if let Some(d) = self.cells_pace_due(pace_now) {
                timeout = timeout.min(d.max(PACE_POLL_MIN));
            }
            let ts = Timespec { tv_sec: timeout.as_secs() as _, tv_nsec: timeout.subsec_nanos() as _ };
            let (wake_ready, pty_flags) = {
                let mut pf = PollFlags::empty();
                if reading {
                    pf |= PollFlags::IN;
                }
                if want_write {
                    pf |= PollFlags::OUT;
                }
                let wake = PollFd::new(self.wake.fd(), PollFlags::IN);
                let mut fds = match self.master.as_ref() {
                    Some(m) if !pf.is_empty() => vec![wake, PollFd::new(m, pf)],
                    _ => vec![wake],
                };
                match poll(&mut fds, Some(&ts)) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => panic!("poll: {e}"),
                }
                (fds[0].revents().contains(PollFlags::IN), fds.get(1).map_or(PollFlags::empty(), |f| f.revents()))
            };
            if wake_ready {
                self.wake.drain();
            }
            if pty_flags.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) && reading {
                // A few reads per wakeup, then back to commands so resizes and input
                // aren't starved by a flood. Between reads, poll per-subscription atomic FRAME_ACK
                // counters so a fresh ack flushes immediately instead of waiting behind the
                // rest of the 8-read burst.
                for step in 0..8 {
                    if step > 0 && !self.cut && self.drain_frame_acks() {
                        self.flush_cells(false);
                    }
                    #[cfg(feature = "test-hooks")]
                    if step == 1 {
                        self.test_hold_at(
                            "G3D_TERMD_TEST_MID_BURST_AFTER_HOLD",
                            "G3D_TERMD_TEST_MID_BURST_AFTER_ENTERED",
                        );
                    }
                    match self.read_once(&mut buf) {
                        Some(true) => {
                            #[cfg(feature = "test-hooks")]
                            if step == 0 {
                                self.test_hold_at(
                                    "G3D_TERMD_TEST_MID_BURST_BEFORE_HOLD",
                                    "G3D_TERMD_TEST_MID_BURST_BEFORE_ENTERED",
                                );
                            }
                            if !self.reading() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                self.drain_frame_acks();
                if !self.cut {
                    self.flush_cells(false);
                }
            }
            if !self.cut
                && (self.cells_sync_due() == Some(Duration::ZERO) || self.has_ready_paced_cells(self.pace_now()))
            {
                self.flush_cells(false);
            }
            if pty_flags.contains(PollFlags::OUT) {
                self.flush_input();
            }
            self.pump_paste();
            self.expire_paste();
            if self.compress_pending && self.last_output.elapsed() >= COMPRESS_IDLE {
                self.compress_step();
            }
            if self.snapshot_due() == Some(Duration::ZERO)
                && let Err(e) = self.save(blob::KIND_SNAPSHOT, false)
            {
                crate::log(&format!("terminal {}: {e}", self.tref.id));
                self.last_snap = Instant::now();
            }
            self.publish_flow();
            if self.sampled.is_none_or(|t| t.elapsed() >= SAMPLE_EVERY) {
                self.sample();
            }
        }
    }

    /// `live`, `blocked` (a blocking owner is behind: termd has stopped reading the program's
    /// output) or `paused` (an upgrade's cut), published when it changes.
    fn publish_flow(&mut self) {
        let flow = if self.cut {
            "paused"
        } else if self.subs.iter().any(|s| s.flow == Flow::Block && s.shared.paused.load(SeqCst)) {
            "blocked"
        } else {
            "live"
        };
        if flow != self.flow_shown {
            self.flow_shown = flow;
            self.tref.stats.slow.lock().unwrap().flow = flow;
        }
    }

    /// The gauges only this thread can read: history rows and the emulator's memory.
    fn sample(&mut self) {
        self.sampled = Some(Instant::now());
        let rows = self.term.scrollback_rows().unwrap_or(0) as u64;
        let memory = self.term.memory_usage().map_or_else(
            |_| g3d_wire::TermMemory::default(),
            |m| g3d_wire::TermMemory {
                resident: m.primary_resident_bytes + m.alternate_resident_bytes,
                compressed: m.primary_compressed_bytes + m.alternate_compressed_bytes,
            },
        );
        let mut slow = self.tref.stats.slow.lock().unwrap();
        slow.scrollback_rows = rows;
        slow.memory = memory;
    }

    /// Every subscription's role, mode, flow and view, as the status document shows them.
    fn publish_subs(&self) {
        let (rows, max) = (u64::from(self.cols_rows().1), self.term.total_rows().unwrap_or(0) as u64);
        let subs = (0..self.subs.len())
            .map(|i| {
                let s = &self.subs[i];
                let view = self.view_top(i).map_or(0, |top| max.saturating_sub(rows).saturating_sub(u64::from(top)));
                SubStat {
                    conn: s.conn,
                    role: s.role,
                    mode: s.mode,
                    flow: s.flow,
                    view,
                    viewport: s.viewport,
                    suspended: s.is_suspended(),
                    shared: s.shared.clone(),
                }
            })
            .collect();
        self.tref.stats.slow.lock().unwrap().subs = subs;
    }

    /// Publishes `subs` and `flow` into `stats.slow` and then queues an `ok` reply.
    ///
    /// Every live `Owner` op replies through this (or `reply_err_published` /
    /// `reply_owned_published`) so an off-owner `Op::Status` right after the reply never observes
    /// stale subscription or flow state.
    fn reply_ok_published<T: Serialize>(&mut self, out: &ConnOut, req: u64, body: &T) {
        self.publish_subs();
        self.publish_flow();
        crate::out::reply_ok(out, req, body);
    }

    /// Publishes `subs` and `flow` into `stats.slow` and then queues an error reply (covering
    /// error paths after a partial state change, such as `INPUT_FULL` / `UNSAFE_PASTE` after
    /// snapping a scrolled-back view to live, or `TOO_LARGE` after pre-resize `read_once` pauses a
    /// blocking owner).
    fn reply_err_published(&mut self, out: &ConnOut, req: u64, code: &str, message: impl Into<String>) {
        self.publish_subs();
        self.publish_flow();
        crate::out::reply_err(out, req, code, message);
    }

    /// Publishes `subs` and `flow` into `stats.slow` and then queues an `owned` error reply.
    fn reply_owned_published(&mut self, out: &ConnOut, req: u64, owner: OwnerInfo) {
        self.publish_subs();
        self.publish_flow();
        let msg = format!("terminal {:?} is owned by connection {} ({})", self.tref.id, owner.conn, owner.client);
        out.frame(frame::encode_json(ty::REPLY, 0, &ReplyErr { req, ok: false, error: WireError::owned(msg, owner) }));
    }

    /// Encodes an `ok` reply in a single pass bounded by `DEFAULT_MAX_FRAME` (`Capture`),
    /// publishing `subs` and `flow` ahead of either reply.
    fn reply_checked_published<B: Serialize>(
        &mut self,
        out: &ConnOut,
        req: u64,
        body: &B,
        rows: u64,
        what: impl Fn() -> String,
    ) -> bool {
        let reply = ReplyOk { req, ok: true, body };
        let max = frame::DEFAULT_MAX_FRAME;
        match frame::try_encode_json(ty::REPLY, 0, &reply, max) {
            Ok(bytes) => {
                self.publish_subs();
                self.publish_flow();
                out.frame(bytes);
                true
            }
            Err(len) => {
                let msg = format!(
                    "{rows} rows are at least {len} B as a reply ({}), over max_frame ({max} B); ask for fewer rows",
                    what()
                );
                self.reply_err_published(out, req, code::TOO_LARGE, msg);
                false
            }
        }
    }

    /// Publishes `subs` and `flow` into `stats.slow` and then queues a pre-encoded `REPLY` frame
    /// (single-pass grid `capture`).
    fn reply_frame_published(&mut self, out: &ConnOut, frame: Vec<u8>) {
        debug_assert_eq!(frame.get(4), Some(&ty::REPLY));
        self.publish_subs();
        self.publish_flow();
        out.frame(frame);
    }

    /// Publishes `subs` and `flow` once and then answers a batch of queued `sync` barriers.
    fn reply_syncs_published(&mut self, syncs: &[PendingSync]) {
        if syncs.is_empty() {
            return;
        }
        self.publish_subs();
        self.publish_flow();
        let seq = self.seq;
        for s in syncs {
            crate::out::reply_ok(&s.out, s.req, &SyncReply { seq });
        }
    }

    /// Publishes `subs` and `flow` once and then refuses a batch of queued `sync` barriers.
    fn reply_syncs_err_published(&mut self, syncs: &[PendingSync], code: &str, message: &str) {
        if syncs.is_empty() {
            return;
        }
        self.publish_subs();
        self.publish_flow();
        for s in syncs {
            crate::out::reply_err(&s.out, s.req, code, message);
        }
    }

    /// Sends a reply on an end-of-life path (`finish` or `refuse`) where the terminal is closing
    /// or already removed from the registry, so no live `status` entry remains to publish first.
    fn reply_terminal_ended(out: &ConnOut, req: u64, res: Result<(), WireError>) {
        match res {
            Ok(()) => crate::out::reply_ok(out, req, &Empty {}),
            Err(err) => crate::out::reply_wire_err(out, req, err),
        }
    }

    /// Test hook (armed only under `test-hooks` + `G3D_TERMD_TEST_HOOKS=1`): when
    /// `G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE` exists, signals
    /// `G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE` and blocks reading one byte (or EOF) from the
    /// hold FIFO right before the trailing `publish_subs()` in `Owner::handle`.
    #[cfg(feature = "test-hooks")]
    fn test_hold_before_publish_subs(&self) {
        self.test_hold_at("G3D_TERMD_TEST_PRE_PUBLISH_HOLD_FILE", "G3D_TERMD_TEST_PRE_PUBLISH_ENTERED_FILE");
    }

    #[cfg(feature = "test-hooks")]
    fn test_hold_at(&self, hold_env: &str, entered_env: &str) {
        if !self.reg.cfg.test_hooks {
            return;
        }
        let Ok(hold_path) = std::env::var(hold_env) else {
            return;
        };
        if !std::path::Path::new(&hold_path).exists() {
            return;
        }
        use std::io::{Read, Write};
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(ep) = std::env::var(entered_env)
            && std::path::Path::new(&ep).exists()
            && let Ok(mut f) = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&ep)
        {
            let _ = f.write_all(b"h\n");
        }
        if let Ok(mut f) = std::fs::File::open(&hold_path) {
            let mut b = [0u8; 1];
            let _ = f.read(&mut b);
        }
    }

    /// One read from the PTY. `Some(true)` = got bytes, `Some(false)` = nothing ready,
    /// `None` = EOF (every slave closed).
    fn read_once(&mut self, buf: &mut [u8]) -> Option<bool> {
        use std::os::fd::AsRawFd;
        let master = self.master.as_ref()?;
        // The high-water mark covers what this read can take BEFORE it runs: a SIGKILL that
        // lands inside the read syscall (the kernel has dequeued the bytes; this thread never
        // runs again) must not lose them uncounted. The read takes at most what QUEUED said,
        // so the mark is exact unless the kill falls between the store and the syscall; then it
        // overstates by bytes the next brain still reads (seq skips ahead; nothing is lost).
        // Measured: without this, a SIGKILL mid-flood lost ~100 uncounted bytes in 1 run of 4.
        let mut avail: libc::c_int = 0;
        // SAFETY: QUEUED into a c_int we own, on an fd we hold.
        let ok = unsafe { libc::ioctl(master.as_raw_fd(), QUEUED as _, &mut avail) } == 0;
        // Nothing queued: a one-byte read still tells EOF from EAGAIN, and a byte that races in
        // between the ioctl and the read stays covered.
        let want = match (ok, avail) {
            (true, n) if n > 0 => (n as usize).min(buf.len()),
            (true, _) => 1,
            (false, _) => buf.len(),
        };
        self.reg.marks.set(self.slot, self.seq + want as u64);
        match rustix::io::read(master, &mut buf[..want]) {
            Ok(0) => {
                self.reg.marks.set(self.slot, self.seq);
                self.eof = true;
                None
            }
            Ok(n) => {
                self.reg.marks.set(self.slot, self.seq + n as u64);
                let chunk: Arc<[u8]> = Arc::from(&buf[..n]);
                self.process(chunk);
                Some(true)
            }
            Err(rustix::io::Errno::AGAIN) | Err(rustix::io::Errno::INTR) => {
                self.reg.marks.set(self.slot, self.seq);
                Some(false)
            }
            Err(_) => {
                // EIO: the slave side is gone.
                self.reg.marks.set(self.slot, self.seq);
                self.eof = true;
                None
            }
        }
    }

    fn sync_mouse_reset_scanner(&mut self) {
        self.mouse_reset.sync_modes(
            self.term.mode(VtMode::X10_MOUSE).unwrap_or(false),
            self.term.mode(VtMode::NORMAL_MOUSE).unwrap_or(false),
            self.term.mode(VtMode::BUTTON_MOUSE).unwrap_or(false),
            self.term.mode(VtMode::ANY_MOUSE).unwrap_or(false),
        );
    }

    fn process(&mut self, chunk: Arc<[u8]>) {
        let has_cells_clipboard =
            self.subs.iter().any(|s| s.mode == Mode::Cells && !s.is_suspended() && s.lag.is_none());
        self.fx.emit_clipboard.set(has_cells_clipboard);
        self.term.vt_write(&chunk);
        let reset_hit = self.mouse_reset.feed(&chunk) | self.fx.reset.take();
        if self.mouse_reset.take_sync_opened() {
            self.cells_sync_epoch = self.cells_sync_epoch.saturating_add(1);
            self.cells_sync_was_on = self.term.mode(VtMode::SYNC_OUTPUT).unwrap_or(false);
        }
        let tracking = self.term.is_mouse_tracking().unwrap_or(false);
        self.sync_mouse_reset_scanner();
        if !tracking {
            self.mouse_grab = None;
            self.cut_released.clear();
        } else if reset_hit {
            // Tracking is still on after the read (e.g. off+on in one chunk, or XTRESTORE):
            // synthesize the grab's release and record `cut_released` so the program never keeps
            // a phantom held button and never receives a duplicate release.
            self.release_mouse_grab_and_remember();
        }
        let start = self.seq;
        self.seq += chunk.len() as u64;
        self.last_output = Instant::now();
        self.tref.stats.last_output_at.store(status::ms_now(), SeqCst);
        self.compress_pending = true;
        self.cells_dirty = true;
        for s in &mut self.subs {
            s.cells_drop_hold = false;
        }
        let _ = self.observe_sync_output();
        // (1.10) Update terminal state and queue `EVENT state` strictly ahead of `OUTPUT` at the
        // new state; legacy per-field events and `bell` still follow `OUTPUT` (1.9 order).
        let legacy = self.apply_effects();
        for i in 0..self.subs.len() {
            let s = &self.subs[i];
            if s.mode != Mode::Raw || s.view.is_some() || s.is_suspended() {
                continue;
            }
            let head = frame::output_head(self.tref.handle, start, chunk.len());
            self.send(i, false, head, Some(chunk.clone()), Some(self.seq));
        }
        self.flush_replies();
        self.emit_legacy_effects(legacy);
    }

    fn flush_replies(&mut self) {
        let r = std::mem::take(&mut *self.fx.replies.borrow_mut());
        if !r.is_empty() {
            // Answers go ahead of anything typed later: the program is waiting for them.
            self.input.splice(0..0, r);
            self.flush_input();
        }
    }

    fn flush_input(&mut self) {
        let Some(master) = self.master.as_ref() else { return };
        while !self.input.is_empty() {
            match rustix::io::write(master, &self.input) {
                Ok(n) => {
                    self.input.drain(..n);
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(_) => break, // AGAIN: wait for POLLOUT; EIO: the program is gone
            }
        }
        self.publish_input();
    }

    /// The status document's view of the input not yet read: the buffer, and an open paste's chunk
    /// waiting for room and what is held behind it; and the paste itself.
    fn publish_input(&self) {
        let p = self.pasting.as_ref();
        let queued = self.input.len() + p.map_or(0, |p| p.held_bytes + p.waiting.as_ref().map_or(0, |w| w.bytes.len()));
        self.tref.stats.input_queued.store(queued as u64, SeqCst);
        let shown = p.map(|p| StatusPaste {
            conn: p.conn,
            since: p.since,
            written: p.stream.written,
            idle_since: p.idle.map(|i| i.1),
        });
        let mut slot = self.tref.stats.paste.lock().unwrap();
        if *slot != shown {
            *slot = shown;
        }
    }

    fn current_modes(&self) -> Modes {
        let m = |x| self.term.mode(x).unwrap_or(false);
        let mouse_tracking = if m(VtMode::ANY_MOUSE) {
            Some(MouseTracking::Any)
        } else if m(VtMode::BUTTON_MOUSE) {
            Some(MouseTracking::Button)
        } else if m(VtMode::NORMAL_MOUSE) {
            Some(MouseTracking::Normal)
        } else if m(VtMode::X10_MOUSE) {
            Some(MouseTracking::X10)
        } else {
            None
        };
        let mouse_format = if m(VtMode::SGR_PIXELS_MOUSE) {
            Some(MouseFormat::SgrPixels)
        } else if m(VtMode::SGR_MOUSE) {
            Some(MouseFormat::Sgr)
        } else if m(VtMode::URXVT_MOUSE) {
            Some(MouseFormat::Urxvt)
        } else if m(VtMode::UTF8_MOUSE) {
            Some(MouseFormat::Utf8)
        } else {
            None
        };
        let kitty = self.term.kitty_keyboard_flags().map(|f| f.bits()).unwrap_or(0);
        Modes {
            alt: matches!(self.term.active_screen(), Ok(Screen::Alternate)),
            mouse: mouse_tracking.is_some(),
            mouse_sgr: m(VtMode::SGR_MOUSE),
            bracketed_paste: m(VtMode::BRACKETED_PASTE),
            app_cursor: m(VtMode::DECCKM),
            focus: m(VtMode::FOCUS_EVENT),
            mouse_tracking,
            mouse_format,
            kitty_keyboard: (kitty != 0).then_some(kitty),
        }
    }

    /// Applies emulator effects (`title`, `bell`, `pwd`, `modes`, `clipboard`) to `Owner` and
    /// `TermRef`, bumps `state_ver` and emits `EVENT state` (strictly ahead of `OUTPUT` for 1.10
    /// handles), and returns the legacy / one-shot events to emit after `OUTPUT`.
    fn apply_effects(&mut self) -> LegacyEffects {
        let mut title_ev = None;
        let mut state_changed = false;
        if self.fx.title.take() {
            let t = repaint::clean_title(self.term.title().unwrap_or(b""));
            if t != self.title {
                self.title = t.clone();
                title_ev = Some(t);
                state_changed = true;
            }
        }
        // One `bell` for however many BELs this read held: a bell is a nudge, not a count.
        let bell = self.fx.bells.replace(0) > 0;
        let mut pwd_ev = None;
        if self.fx.pwd.take() {
            let p = String::from_utf8_lossy(self.term.pwd().unwrap_or(b"")).into_owned();
            if p != self.pwd {
                state_changed = true;
            }
            self.pwd = p;
            self.tref.stats.slow.lock().unwrap().pwd.clone_from(&self.pwd);
            pwd_ev = Some(self.pwd.clone());
        }
        let mut modes_ev = None;
        let m = self.current_modes();
        if m != self.modes {
            if !m.mouse {
                self.mouse_grab = None;
                self.cut_released.clear();
            }
            self.modes = m;
            modes_ev = Some(m);
            state_changed = true;
        }
        let clipboard: Vec<(String, String)> = {
            let mut q = self.fx.clipboard.borrow_mut();
            self.fx.clipboard_bytes.set(0);
            q.drain(..).collect()
        };
        {
            let mut info = self.tref.info.lock().unwrap();
            info.seq = self.seq;
            info.alt = self.modes.alt;
            info.title.clone_from(&self.title);
        }
        if state_changed {
            self.state_ver += 1;
            self.emit_state_all(false, None);
        }
        LegacyEffects { title: title_ev, bell, pwd: pwd_ev, modes: modes_ev, clipboard }
    }

    fn emit_legacy_effects(&mut self, fx: LegacyEffects) {
        if let Some(title) = fx.title {
            self.legacy_event_all(false, &Event::Title { title });
        }
        if fx.bell {
            let bytes = frame::encode_json(ty::EVENT, self.tref.handle, &Event::Bell);
            for i in 0..self.subs.len() {
                if !self.subs[i].is_suspended() {
                    self.send(i, false, bytes.clone(), None, None);
                }
            }
        }
        for (selection, text) in fx.clipboard {
            if !self.subs.iter().any(|s| s.mode == Mode::Cells && !s.is_suspended() && s.lag.is_none()) {
                break;
            }
            let ev = Event::Clipboard { selection, text };
            let Ok(bytes) = frame::try_encode_json(ty::EVENT, self.tref.handle, &ev, frame::DEFAULT_MAX_FRAME) else {
                continue;
            };
            for i in 0..self.subs.len() {
                if self.subs[i].mode == Mode::Cells && !self.subs[i].is_suspended() && self.subs[i].lag.is_none() {
                    self.send(i, false, bytes.clone(), None, None);
                }
            }
        }
        if let Some(pwd) = fx.pwd {
            self.legacy_event_all(false, &Event::Pwd { pwd });
        }
        if let Some(m) = fx.modes {
            self.legacy_event_all(false, &Event::Modes(m));
        }
    }

    /// Queues a frame for subscription `i` under its flow (PROTOCOL.md, "Flow control").
    /// `end` is where a data frame leaves the subscriber's stream (an `OUTPUT`'s end, a
    /// `REPAINT`'s `seq`), `None` for an event. `keep` frames (`role`, `lagged`, `exit`,
    /// `closed`, `error`) are never dropped. A lossy subscriber whose queue would pass
    /// the lossy limit (`--lossy-queue`) starts lagging: its queued frames go, nothing but `keep` frames is
    /// queued for it, and `resync_drained` catches it up once it has read what was left.
    /// An empty queue always takes the frame, so one large repaint can't start a lag.
    fn send(&mut self, i: usize, keep: bool, head: Vec<u8>, body: Option<Arc<[u8]>>, end: Option<u64>) -> bool {
        let s = &mut self.subs[i];
        if s.lag.is_some() && !keep {
            return false;
        }
        let len = head.len() + body.as_ref().map_or(0, |b| b.len());
        // Count only droppable (non-`Keep`) queued bytes toward the lossy threshold so a `Keep`
        // frame ahead of a repaint (initial/unsuspend/resync `EVENT state`, `EVENT lagged`) never
        // causes an empty data queue to trip lag on a large history repaint.
        let droppable = s.shared.droppable_queued.load(SeqCst);
        if s.flow == Flow::Lossy && !keep && droppable > 0 && droppable + len > lossy_max() {
            let dropped = s.out.drop_sub_frames(&s.shared);
            s.lag = Some(if s.mode == Mode::Cells {
                let cur_data = if end.is_some() { len as u64 } else { 0 };
                LagState::Cells(dropped.data_bytes.saturating_add(cur_data))
            } else {
                LagState::Raw(dropped.stop.unwrap_or(s.sent_end))
            });
            s.cells_frame_id = 0;
            s.cells_baseline.reset();
            s.shared.lagging.store(true, SeqCst);
            // It may have drained already; otherwise written() wakes us when it does.
            self.wake.wake();
            return false;
        }
        let kind = match (keep, end) {
            (true, _) => Kind::Keep,
            (false, Some(_)) => Kind::Data { prev_end: s.sent_end },
            (false, None) => Kind::Event,
        };
        s.out.sub_frame(&s.shared, kind, head, body);
        if let Some(e) = end {
            s.sent_end = e;
        }
        if s.flow == Flow::Block {
            s.shared.maybe_pause();
        }
        true
    }

    /// Catches up every lagging subscriber that has read all it was left: one `lagged`,
    /// then a `REPAINT` (raw) or a `size` event (`mode: "none"`), then the state events.
    fn resync_drained(&mut self) {
        for i in 0..self.subs.len() {
            if self.subs[i].is_suspended() {
                self.subs[i].lag = None;
                self.subs[i].shared.lagging.store(false, SeqCst);
                continue;
            }
            let Some(from) = self.subs[i].lag else { continue };
            if self.subs[i].shared.queued.load(SeqCst) != 0 {
                continue;
            }
            self.subs[i].lag = None;
            self.subs[i].shared.lagging.store(false, SeqCst);
            self.subs[i].shared.lags.fetch_add(1, SeqCst);
            let dropped = self.lag_dropped(i, from);
            self.reg.errors.record(
                "lagged",
                Some(&self.tref.id),
                format!(
                    "a lossy subscriber (connection {}) fell {} behind; {dropped} B skipped, then resynced",
                    self.subs[i].conn,
                    status_size(lossy_max() as u64)
                ),
            );
            self.event_to(i, true, &Event::Lagged { dropped, seq: self.seq });
            if self.subs[i].mode == Mode::Cells {
                let now = self.pace_now();
                let s = &mut self.subs[i];
                if let Some(counter) = &s.cells_frame_acks {
                    counter.swap(0, AcqRel);
                }
                s.cells_inflight_window = CELLS_INFLIGHT_WINDOW;
                s.cells_pace.reset(now);
                s.cells_drop_hold = false;
            }
            if self.subs[i].state_events {
                // (1.10) Restate current `EVENT state` (`keep: true`) strictly ahead of `REPAINT`
                // (no ver bump, and kept out of the lossy droppable byte check).
                self.emit_state_to(i, true, None);
                if matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
                    match self.view_top(i) {
                        Some(top) => self.push_view_repaint(i, top),
                        None => self.push_live_repaint(i, 0),
                    }
                }
            } else {
                if matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
                    match self.view_top(i) {
                        Some(top) => self.push_view_repaint(i, top),
                        None => self.push_live_repaint(i, 0),
                    }
                } else {
                    let (cols, rows) = self.cols_rows();
                    self.event_to(i, false, &Event::Size { cols, rows, seq: self.seq });
                }
                self.send_state(i);
            }
        }
    }

    /// The `OUTPUT` (raw) or dropped `CELLS` wire bytes (cells) a lagging subscriber did not get:
    /// none for `mode: "none"`, scrolled-back views, or a paced `mode: "cells"` subscriber that
    /// lagged only on events while holding window-gated screen updates.
    fn lag_dropped(&self, i: usize, lag: LagState) -> u64 {
        let s = &self.subs[i];
        if s.view.is_some() {
            return 0;
        }
        match (s.mode, lag) {
            (Mode::Raw, LagState::Raw(from)) => self.seq.saturating_sub(from),
            (Mode::Cells, LagState::Cells(bytes)) => bytes,
            _ => 0,
        }
    }

    /// The terminal's state as events, for a subscriber that has none of it yet or lost
    /// some: `modes`, then `title` and `pwd` when the program set them, then (1.9) `owner` and
    /// `writer` (`null` when vacant / none).
    fn send_state(&mut self, i: usize) {
        self.event_to(i, false, &Event::Modes(self.modes));
        if !self.title.is_empty() {
            self.event_to(i, false, &Event::Title { title: self.title.clone() });
        }
        if !self.pwd.is_empty() {
            self.event_to(i, false, &Event::Pwd { pwd: self.pwd.clone() });
        }
        let owner = self.current_owner();
        self.event_to(i, false, &Event::Owner { owner, owner_seq: Some(self.owner_seq), reason: None });
        let writer = self.last_writer.clone();
        self.event_to(i, false, &Event::Writer { writer });
    }

    fn state_event_for(&self, i: usize, reason: Option<StateReason>) -> Event {
        let s = &self.subs[i];
        let (cols, rows) = self.cols_rows();
        let transient = self.lease.as_ref().is_some_and(|l| l.owner == s.conn);
        let lease = self.lease.as_ref().filter(|l| l.owner == s.conn).map(|l| l.token.clone());
        Event::State(Box::new(StateEvent {
            ver: self.state_ver,
            generation: self.reg.hold.welcome.generation,
            created_at: self.created_at,
            cols,
            rows,
            modes: self.modes,
            title: self.title.clone(),
            pwd: self.pwd.clone(),
            owner: self.current_owner(),
            last_writer: self.last_writer.clone(),
            you: StateYou {
                conn: s.conn,
                role: s.role,
                transient,
                lease,
                viewport: s.viewport,
                suspended: s.is_suspended(),
            },
            reason,
        }))
    }

    fn emit_state_to(&mut self, i: usize, keep: bool, reason: Option<StateReason>) {
        if !self.subs[i].state_events || self.subs[i].is_suspended() {
            return;
        }
        let ev = self.state_event_for(i, reason);
        self.event_to(i, keep, &ev);
    }

    /// Emits the one initial `EVENT state` right after `SubscribeReply` (sent as `Keep`, even when
    /// `is_suspended()`, so the viewer learns `created_at`, `ver`, and `you.suspended`, an
    /// immediate `suspend` under backpressure cannot drop it, and it never counts against the
    /// lossy check of a large initial `history_rows` `REPAINT`).
    fn emit_initial_state_to(&mut self, i: usize) {
        if !self.subs[i].state_events {
            return;
        }
        let ev = self.state_event_for(i, None);
        self.event_to(i, true, &ev);
    }

    fn emit_state_range(&mut self, range: std::ops::Range<usize>, keep: bool, reason: Option<StateReason>) {
        for i in range {
            if self.subs[i].state_events && !self.subs[i].is_suspended() {
                self.emit_state_to(i, keep, reason);
            }
        }
    }

    fn emit_state_all(&mut self, keep: bool, reason: Option<StateReason>) {
        self.emit_state_range(0..self.subs.len(), keep, reason);
    }

    fn legacy_event_to(&mut self, i: usize, keep: bool, ev: &Event) {
        if !self.subs[i].state_events && !self.subs[i].is_suspended() {
            self.event_to(i, keep, ev);
        }
    }

    fn legacy_event_range(&mut self, range: std::ops::Range<usize>, keep: bool, ev: &Event) {
        let mut bytes = None;
        for i in range {
            if !self.subs[i].state_events && !self.subs[i].is_suspended() {
                let b = bytes.get_or_insert_with(|| frame::encode_json(ty::EVENT, self.tref.handle, ev));
                self.send(i, keep, b.clone(), None, None);
            }
        }
    }

    fn legacy_event_all(&mut self, keep: bool, ev: &Event) {
        self.legacy_event_range(0..self.subs.len(), keep, ev);
    }

    fn event_to(&mut self, i: usize, keep: bool, ev: &Event) {
        let bytes = frame::encode_json(ty::EVENT, self.tref.handle, ev);
        self.send(i, keep, bytes, None, None);
    }

    fn event_all(&mut self, keep: bool, ev: &Event) {
        let bytes = frame::encode_json(ty::EVENT, self.tref.handle, ev);
        for i in 0..self.subs.len() {
            self.send(i, keep, bytes.clone(), None, None);
        }
    }

    fn push_live_repaint(&mut self, i: usize, history_rows: u32) {
        if self.subs[i].mode == Mode::Cells {
            self.push_live_cells_full(i);
            return;
        }
        if self.subs[i].lag.is_some() || self.subs[i].is_suspended() {
            return; // its resync or unsuspend repaints it
        }
        let vt = repaint::live(&mut self.term, history_rows);
        let (cols, rows) = self.cols_rows();
        let head = RepaintHead { seq: self.seq, cols, rows, flags: 0 };
        self.send(i, false, frame::encode_repaint(self.tref.handle, head, &vt), None, Some(self.seq));
    }

    fn cells_payload_fits(body_len: usize) -> bool {
        g3d_wire::CELLS_PREFIX_LEN.saturating_add(body_len) <= frame::DEFAULT_MAX_FRAME
    }

    fn log_cells_error_once(&mut self, msg: String) {
        if !self.cells_error_logged {
            crate::log(&msg);
            self.cells_error_logged = true;
        }
    }

    /// Invalidates the `CELLS` delta baseline and zeroes `cells_frame_id` on every live
    /// `Mode::Cells` subscriber so the next flush emits a fresh `FULL` rather than a delta
    /// against a corrupted or skipped baseline.
    fn invalidate_cells_live(&mut self) {
        if let Some(c) = &mut self.cells {
            c.invalidate();
        }
        for s in &mut self.subs {
            if s.mode == Mode::Cells && s.view.is_none() {
                s.cells_frame_id = 0;
                s.cells_baseline.reset();
            }
        }
    }

    /// Releases the lazy `CellsTracker` (~136 KiB) once no `Mode::Cells` subscriber remains.
    fn maybe_drop_cells_tracker(&mut self) {
        if !self.subs.iter().any(|s| s.mode == Mode::Cells) {
            self.cells = None;
            self.cells_dirty = false;
            self.cells_error_logged = false;
        }
    }

    /// Single sender for live `CELLS` frames: queues the frame, updates `cells_frame_id`,
    /// `cells_baseline`, and `cells_sync_epoch`, decrements `cells_inflight_window` via
    /// `saturating_sub(1)`, and deducts `1.0` token floored at `0.0` (protocol 1.15/1.16: every
    /// live non-`VIEW` `CELLS` frame sent — paced or forced `FULL` — consumes one window slot and
    /// one pace token).
    fn send_live_cells_frame(
        &mut self,
        i: usize,
        enc: &crate::cells::EncodedCells,
        baseline: &crate::cells::CellsBaseline,
        sync_epoch: u64,
        now: Instant,
    ) -> bool {
        let next_id = if enc.is_full { 1 } else { self.subs[i].cells_frame_id + 1 };
        let seq = self.seq;
        let head = g3d_wire::cells_head(self.tref.handle, seq, next_id, enc.body.len());
        if self.send(i, false, head, Some(enc.body.clone()), Some(seq)) {
            let s = &mut self.subs[i];
            s.cells_frame_id = next_id;
            s.cells_baseline.clone_from(baseline);
            s.cells_sync_epoch = sync_epoch;
            s.cells_inflight_window = s.cells_inflight_window.saturating_sub(1);
            s.cells_pace.consume_one(now);
            s.cells_drop_hold = false;
            true
        } else {
            false
        }
    }

    /// Flushes pending screen changes to every eligible live `Mode::Cells` subscriber, gated by
    /// the IO sliding window (`cells_inflight_window > 0`), per-subscriber leading-edge token
    /// bucket (`pace_tokens >= 1.0`), and `DECSET 2026` (`SYNC_OUTPUT`, up to `CELLS_SYNC_HOLD_MAX`).
    /// When `force` is true (final screen before terminal exit/close), window, pace, and DEC 2026
    /// holds are all bypassed.
    fn flush_cells(&mut self, force: bool) {
        if !force && self.observe_sync_output() {
            return;
        }
        let now = self.pace_now();
        let mut eligible: Vec<usize> = Vec::new();
        let mut any_live = false;
        for (i, s) in self.subs.iter().enumerate() {
            if s.mode == Mode::Cells && s.view.is_none() && !s.is_suspended() && s.lag.is_none() {
                any_live = true;
                if (force || (s.cells_inflight_window > 0 && s.cells_pace.is_ready(now)))
                    && self.cells_sub_has_pending(s)
                {
                    eligible.push(i);
                }
            }
        }
        if eligible.is_empty() {
            if self.cells_dirty && !any_live {
                self.cells_dirty = false;
                if let Some(c) = &mut self.cells {
                    c.invalidate();
                }
            }
            return;
        }
        if self.cells.is_none() {
            match crate::cells::CellsTracker::new() {
                Ok(t) => self.cells = Some(t),
                Err(e) => {
                    self.cells_dirty = false;
                    self.invalidate_cells_live();
                    for &i in &eligible {
                        self.subs[i].cells_drop_hold = true;
                    }
                    self.log_cells_error_once(format!("terminal {}: cells tracker init: {e}", self.tref.id));
                    return;
                }
            }
        }
        let seq = self.seq;
        let suppress_sync_active = self.cells_sync_released || force;
        let cur_sync_epoch = self.cells_sync_epoch;
        type EncodedList = Vec<(usize, Option<crate::cells::EncodedCells>)>;
        type CacheKey = (Option<(u64, u64)>, bool);
        type CacheEntry = (CacheKey, Option<crate::cells::EncodedCells>);
        let encode_res: Result<(EncodedList, crate::cells::CellsBaseline), String> = (|| {
            let tracker = self.cells.as_mut().expect("initialized above");
            let mut synced = tracker.sync(&self.term, suppress_sync_active, cur_sync_epoch)?;
            let cur_epoch = synced.epoch();
            let cur_gen = synced.rev();
            let mut cache: Vec<CacheEntry> = Vec::new();
            let mut results: EncodedList = Vec::with_capacity(eligible.len());
            for &i in &eligible {
                let s = &self.subs[i];
                let sub_uses_sync = s.cells_sync_epoch != cur_sync_epoch;
                if s.cells_frame_id != 0
                    && !sub_uses_sync
                    && s.cells_baseline.epoch() == cur_epoch
                    && s.cells_baseline.last_gen() == cur_gen
                {
                    continue;
                }
                let base_key = if s.cells_frame_id == 0 { None } else { s.cells_baseline.cache_key(cur_epoch) };
                let key = (base_key, sub_uses_sync);
                let enc = if let Some((_, cached)) = cache.iter().find(|(k, _)| *k == key) {
                    cached.as_ref().map(|e| crate::cells::EncodedCells { is_full: e.is_full, body: e.body.clone() })
                } else {
                    let built = match base_key {
                        None => Some(synced.encode_full(seq, sub_uses_sync)?),
                        Some(_) => synced.encode_delta(&s.cells_baseline, seq, sub_uses_sync)?,
                    };
                    let copy =
                        built.as_ref().map(|e| crate::cells::EncodedCells { is_full: e.is_full, body: e.body.clone() });
                    cache.push((key, built));
                    copy
                };
                results.push((i, enc));
            }
            let cur_baseline = synced.to_baseline();
            Ok((results, cur_baseline))
        })();
        let (results, cur_baseline) = match encode_res {
            Ok(v) => {
                self.cells_dirty = false;
                v
            }
            Err(e) => {
                self.cells_dirty = false;
                self.invalidate_cells_live();
                for &i in &eligible {
                    self.subs[i].cells_drop_hold = true;
                }
                self.log_cells_error_once(format!("terminal {}: cells delta encode: {e}", self.tref.id));
                return;
            }
        };
        for (i, enc) in results {
            match enc {
                None => {
                    // Intermediate changes cancelled out relative to this subscriber's baseline:
                    // advance baseline, send nothing, and preserve window & tokens.
                    self.subs[i].cells_baseline.clone_from(&cur_baseline);
                    self.subs[i].cells_drop_hold = false;
                }
                Some(enc) => {
                    if !Self::cells_payload_fits(enc.body.len()) {
                        let payload_len = g3d_wire::CELLS_PREFIX_LEN.saturating_add(enc.body.len());
                        self.subs[i].cells_frame_id = 0;
                        self.subs[i].cells_baseline.reset();
                        self.subs[i].cells_drop_hold = true;
                        self.log_cells_error_once(format!(
                            "terminal {}: CELLS frame ({payload_len} B) exceeds max_frame ({} B); dropping frame",
                            self.tref.id,
                            frame::DEFAULT_MAX_FRAME
                        ));
                        continue;
                    }
                    self.cells_error_logged = false;
                    self.send_live_cells_frame(i, &enc, &cur_baseline, cur_sync_epoch, now);
                }
            }
        }
    }

    fn push_live_cells_full(&mut self, i: usize) {
        self.push_live_cells_full_indices(&[i]);
    }

    /// Encodes forced `CELLS (FULL)` bodies (at most two: `USES_SYNC = 0` and `USES_SYNC = 1`)
    /// and sends them to every ready `Mode::Cells` subscriber in `indices` (bypasses window and
    /// token wait, and decrements `cells_inflight_window` and `pace_tokens` on send). Syncs `CellsTracker`
    /// once without disturbing other live subscribers' baselines.
    fn push_live_cells_full_indices(&mut self, indices: &[usize]) {
        let mut ready: Vec<usize> = Vec::with_capacity(indices.len());
        for &i in indices {
            if self.subs[i].lag.is_some() || self.subs[i].is_suspended() {
                self.subs[i].cells_frame_id = 0;
                self.subs[i].cells_baseline.reset();
                self.subs[i].cells_drop_hold = false;
            } else {
                ready.push(i);
            }
        }
        if ready.is_empty() {
            return;
        }
        let now = self.pace_now();
        if self.cells.is_none() {
            match crate::cells::CellsTracker::new() {
                Ok(t) => self.cells = Some(t),
                Err(e) => {
                    self.cells_dirty = false;
                    self.invalidate_cells_live();
                    for &i in &ready {
                        self.subs[i].cells_drop_hold = true;
                    }
                    self.log_cells_error_once(format!("terminal {}: cells tracker init: {e}", self.tref.id));
                    return;
                }
            }
        }
        let seq = self.seq;
        let _ = self.observe_sync_output();
        let suppress_sync_active = self.cells_sync_released;
        let cur_sync_epoch = self.cells_sync_epoch;
        let need_plain = ready.iter().any(|&i| self.subs[i].cells_sync_epoch == cur_sync_epoch);
        let need_sync = ready.iter().any(|&i| self.subs[i].cells_sync_epoch != cur_sync_epoch);
        type FullPair = (Option<crate::cells::EncodedCells>, Option<crate::cells::EncodedCells>);
        let encode_res: Result<(FullPair, crate::cells::CellsBaseline), String> = (|| {
            let tracker = self.cells.as_mut().expect("initialized above");
            let mut synced = tracker.sync(&self.term, suppress_sync_active, cur_sync_epoch)?;
            let enc_plain = need_plain.then(|| synced.encode_full(seq, false)).transpose()?;
            let enc_sync = need_sync.then(|| synced.encode_full(seq, true)).transpose()?;
            let cur_baseline = synced.to_baseline();
            Ok(((enc_plain, enc_sync), cur_baseline))
        })();
        let ((enc_plain, enc_sync), cur_baseline) = match encode_res {
            Ok(v) => {
                self.cells_dirty = false;
                v
            }
            Err(e) => {
                self.cells_dirty = false;
                self.invalidate_cells_live();
                for &i in &ready {
                    self.subs[i].cells_drop_hold = true;
                }
                self.log_cells_error_once(format!("terminal {}: cells full encode: {e}", self.tref.id));
                return;
            }
        };
        for i in ready {
            let sub_uses_sync = self.subs[i].cells_sync_epoch != cur_sync_epoch;
            let encoded = if sub_uses_sync {
                enc_sync.as_ref().expect("encoded when needed")
            } else {
                enc_plain.as_ref().expect("encoded when needed")
            };
            if !Self::cells_payload_fits(encoded.body.len()) {
                let payload_len = g3d_wire::CELLS_PREFIX_LEN.saturating_add(encoded.body.len());
                self.subs[i].cells_frame_id = 0;
                self.subs[i].cells_baseline.reset();
                self.subs[i].cells_drop_hold = true;
                self.log_cells_error_once(format!(
                    "terminal {}: CELLS FULL ({payload_len} B) exceeds max_frame ({} B); dropping frame",
                    self.tref.id,
                    frame::DEFAULT_MAX_FRAME
                ));
                continue;
            }
            self.cells_error_logged = false;
            self.send_live_cells_frame(i, encoded, &cur_baseline, cur_sync_epoch, now);
        }
    }

    fn push_view_cells(&mut self, i: usize, top: u32) {
        self.subs[i].cells_frame_id = 0;
        self.subs[i].cells_baseline.reset();
        if self.subs[i].lag.is_some() || self.subs[i].is_suspended() {
            return;
        }
        let encoded = match crate::cells::encode_view_cells(&self.term, self.seq, top) {
            Ok(enc) => enc,
            Err(e) => {
                self.log_cells_error_once(format!("terminal {}: cells view encode: {e}", self.tref.id));
                return;
            }
        };
        if !Self::cells_payload_fits(encoded.body.len()) {
            let payload_len = g3d_wire::CELLS_PREFIX_LEN.saturating_add(encoded.body.len());
            self.log_cells_error_once(format!(
                "terminal {}: CELLS VIEW ({payload_len} B) exceeds max_frame ({} B); dropping frame",
                self.tref.id,
                frame::DEFAULT_MAX_FRAME
            ));
            return;
        }
        self.cells_error_logged = false;
        let head = g3d_wire::cells_head(self.tref.handle, self.seq, 1, encoded.body.len());
        // A VIEW reply answers a scrollback request and leaves `cells_inflight_window` and `cells_pace` untouched.
        self.send(i, false, head, Some(encoded.body), Some(self.seq));
    }

    fn update_counts(&self) {
        let mut c = SubscriberCounts::default();
        for s in &self.subs {
            match s.role {
                Role::Own => c.own += 1,
                Role::Attach => c.attach += 1,
                Role::Watch => c.watch += 1,
            }
        }
        let owner = self.current_owner();
        let mut info = self.tref.info.lock().unwrap();
        info.subscribers = c;
        info.owner = owner;
    }

    fn current_owner(&self) -> Option<OwnerInfo> {
        self.owner_index().map(|idx| self.owner_info(idx))
    }

    /// (1.9, feature `writer_meta`) Records subscription `i` as the most recent interactive writer,
    /// publishing `stats.slow.last_writer` immediately and returning `Some(w)` if `EVENT writer`
    /// should be emitted (allowing replying ops to publish before replying and emit `EVENT writer`
    /// after the reply).
    fn record_writer(&mut self, i: usize) -> Option<WriterInfo> {
        let conn = self.subs[i].conn;
        if self.last_writer.as_ref().is_some_and(|w| w.conn == conn) {
            return None;
        }
        let w = WriterInfo { conn, client: self.subs[i].client.clone() };
        self.last_writer = Some(w.clone());
        self.tref.stats.slow.lock().unwrap().last_writer = Some(w.clone());
        Some(w)
    }

    /// Emits `EVENT writer` (1.9) and `EVENT state` (1.10) after `record_writer` returned a new
    /// writer.
    fn emit_writer_changed(&mut self, w: WriterInfo) {
        self.state_ver += 1;
        self.legacy_event_all(false, &Event::Writer { writer: Some(w) });
        self.emit_state_all(false, None);
    }

    /// (1.9, feature `writer_meta`) Records subscription `i` as the most recent interactive writer,
    /// emitting edge-triggered `EVENT writer` (1.9) / `EVENT state` (1.10) only when the writer's
    /// `conn` changes.
    fn note_writer(&mut self, i: usize) {
        if let Some(w) = self.record_writer(i) {
            self.emit_writer_changed(w);
        }
    }

    /// Clears `last_writer` if it belonged to `conn` (on `unsubscribe` or `Detach`), emits
    /// `EVENT writer` with `null` to legacy subscribers, and returns whether `last_writer` changed
    /// so the caller can coalesce any `EVENT state` bump with ownership teardown.
    fn clear_last_writer_of_inner(&mut self, conn: ConnId) -> bool {
        if self.last_writer.as_ref().is_some_and(|w| w.conn == conn) {
            self.last_writer = None;
            self.tref.stats.slow.lock().unwrap().last_writer = None;
            self.legacy_event_all(false, &Event::Writer { writer: None });
            true
        } else {
            false
        }
    }

    fn sub_index(&self, conn: ConnId) -> Option<usize> {
        self.subs.iter().position(|s| s.conn == conn)
    }

    fn owner_index(&self) -> Option<usize> {
        self.subs.iter().position(|s| s.role == Role::Own)
    }

    fn owner_info(&self, idx: usize) -> OwnerInfo {
        let s = &self.subs[idx];
        OwnerInfo {
            conn: s.conn,
            client: s.client.clone(),
            transient: self.lease.as_ref().is_some_and(|l| l.owner == s.conn),
        }
    }

    fn prior_owner_index(&self, prior: Option<ConnId>, exclude: ConnId) -> Option<usize> {
        prior.filter(|&c| c != exclude).and_then(|c| self.sub_index(c)).filter(|&j| self.subs[j].role != Role::Watch)
    }

    /// Clears references to `conn` as a remembered prior or reinstated owner when its subscription
    /// ends (`unsubscribe` or `Detach`), so re-subscribing later on the same connection as
    /// `attach` is never mistaken for the original prior-owner subscription.
    fn clear_prior_owner(&mut self, conn: ConnId) {
        if let Some(l) = self.lease.as_mut()
            && l.prior_owner == Some(conn)
        {
            l.prior_owner = None;
        }
        if let Some(ll) = self.last_lease.as_mut() {
            if ll.prior_owner == Some(conn) {
                ll.prior_owner = None;
            }
            if ll.reinstated_owner == Some(conn) {
                ll.reinstated_owner = None;
            }
        }
    }

    fn matches_last_lease(&self, tok: Option<&str>) -> bool {
        let generation = self.reg.hold.welcome.generation;
        tok.is_some_and(|t| self.last_lease.as_ref().is_some_and(|ll| ll.token == t && ll.generation == generation))
    }

    fn recall_allows_owner(&self, owner_conn: ConnId) -> bool {
        self.last_lease.as_ref().is_some_and(|ll| ll.reinstated_owner == Some(owner_conn))
    }

    /// Makes subscription `i` the owner, with the flow it asked for at subscribe, else
    /// `block` (or `lossy` while suspended or in `Mode::Cells`). Any other owner is demoted first.
    fn make_owner(&mut self, i: usize) {
        self.demote_owners(Some(i), None);
        let s = &mut self.subs[i];
        s.role = Role::Own;
        s.flow = effective_flow(s.mode, Role::Own, s.want_flow, s.is_suspended());
        if s.flow == Flow::Block {
            s.shared.maybe_pause();
        }
    }

    /// Reinstates `j` as durable owner with its original `want_flow` preference (or `lossy` while
    /// suspended or in `Mode::Cells`) and notifies it.
    fn reinstate_owner(&mut self, j: usize) {
        let s = &mut self.subs[j];
        s.role = Role::Own;
        s.flow = effective_flow(s.mode, Role::Own, s.want_flow, s.is_suspended());
        if s.flow == Flow::Block {
            s.shared.maybe_pause();
        }
        self.legacy_event_to(j, true, &Event::Role { role: Role::Own, reason: None });
    }

    /// Applies an effective `is_suspended()` transition for subscription `i` (called after
    /// updating `handle_suspended` or `conn_suspended`).
    fn apply_suspend(&mut self, i: usize, was_suspended: bool) {
        let now_suspended = self.subs[i].is_suspended();
        if now_suspended == was_suspended {
            return;
        }
        if now_suspended {
            // Effective `false -> true`: drop queued non-Keep frames, demote Block -> Lossy so a
            // suspended owner never stalls the PTY, clear lag, preserve role and lease, bump
            // `state_ver` (routine `EVENT state` is deferred while suspended).
            let s = &mut self.subs[i];
            let was_paused = s.shared.paused.swap(false, SeqCst);
            s.flow = Flow::Lossy;
            s.out.drop_sub_frames(&s.shared);
            s.sent_end = self.seq;
            s.lag = None;
            s.cells_frame_id = 0;
            s.cells_baseline.reset();
            s.cells_inflight_window = 0;
            s.cells_drop_hold = false;
            if let Some(counter) = &s.cells_frame_acks {
                counter.swap(0, AcqRel);
            }
            s.shared.lagging.store(false, SeqCst);
            if was_paused {
                self.wake.wake();
            }
            self.state_ver += 1;
        } else {
            // Effective `true -> false`: restore owner's requested flow, drain any stale
            // pre-suspend `FRAME_ACK` counts and reset cells sliding window (`CELLS_INFLIGHT_WINDOW`)
            // and token bucket (`CELLS_BURST`), bump `state_ver`, send one authoritative `EVENT state`
            // (`keep: true`) at current `ver`, then a fresh `REPAINT` / `CELLS (FULL)` (carrying
            // any pending `history_rows` requested while suspended, strictly ahead of any
            // subsequent `OUTPUT`).
            let now = self.pace_now();
            let history_rows = {
                let s = &mut self.subs[i];
                s.flow = effective_flow(s.mode, s.role, s.want_flow, false);
                if s.mode == Mode::Cells {
                    if let Some(counter) = &s.cells_frame_acks {
                        counter.swap(0, AcqRel);
                    }
                    s.cells_inflight_window = CELLS_INFLIGHT_WINDOW;
                    s.cells_pace.reset(now);
                    s.cells_drop_hold = false;
                }
                std::mem::take(&mut s.pending_history_rows)
            };
            self.state_ver += 1;
            if self.subs[i].state_events {
                self.emit_state_to(i, true, None);
                if matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
                    match self.view_top(i) {
                        Some(top) => self.push_view_repaint(i, top),
                        None => self.push_live_repaint(i, history_rows),
                    }
                }
            } else {
                if matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
                    match self.view_top(i) {
                        Some(top) => self.push_view_repaint(i, top),
                        None => self.push_live_repaint(i, history_rows),
                    }
                } else {
                    let (cols, rows) = self.cols_rows();
                    self.event_to(i, false, &Event::Size { cols, rows, seq: self.seq });
                }
                let role = self.subs[i].role;
                self.event_to(i, true, &Event::Role { role, reason: None });
                self.send_state(i);
            }
            if self.subs[i].flow == Flow::Block {
                self.subs[i].shared.maybe_pause();
            }
        }
    }

    /// Timerless immediate restore when a transient lessee leaves via `unsubscribe` or EOF.
    /// Called after the lessee's subscription has been removed from `self.subs`.
    fn restore_lease_on_leave(&mut self, lease: ActiveLease) {
        let prior_idx = self.prior_owner_index(lease.prior_owner, lease.owner);
        let (pre_cols, pre_rows) = lease.pre_lease_size;
        let (resized, failed) = match self.set_size(pre_cols, pre_rows, prior_idx) {
            Ok(r) => (r, false),
            Err(e) => {
                let msg =
                    format!("could not restore pre-lease size {pre_cols}x{pre_rows} after transient owner left: {e}");
                crate::log(&format!("terminal {}: {msg}", self.tref.id));
                self.reg.errors.record("restore_failed", Some(&self.tref.id), msg);
                (None, true)
            }
        };
        let reinstated = prior_idx.map(|j| {
            self.reinstate_owner(j);
            self.subs[j].conn
        });
        self.update_counts();
        self.owner_seq += 1;
        self.state_ver += 1;
        let owner = self.current_owner();
        self.legacy_event_all(false, &Event::Owner { owner, owner_seq: Some(self.owner_seq), reason: None });
        self.emit_state_all(false, Some(StateReason::Release));
        if let Some(r) = resized {
            self.announce_size(r);
        }
        self.last_lease = if failed {
            None
        } else {
            Some(LastLease {
                token: lease.token,
                pre_lease_size: lease.pre_lease_size,
                prior_owner: lease.prior_owner,
                generation: lease.generation,
                reinstated_owner: reinstated,
            })
        };
    }

    /// Upgrade cut (`TermOp::Cut`): restore `pre_lease_size` before the handoff blob is encoded
    /// and drop all lease state so `G3DBLOB1` needs no changes and generation `G+1` starts clean.
    fn restore_lease_on_cut(&mut self) {
        self.last_lease = None;
        let Some(lease) = self.lease.take() else { return };
        let prior_idx = self.prior_owner_index(lease.prior_owner, lease.owner);
        let (pre_cols, pre_rows) = lease.pre_lease_size;
        // `self.cut` is already true so `reply_cut_paste` published `flow = "paused"`, but we
        // still drain old-size PTY bytes before restoring `pre_lease_size` (matching the original
        // cut behaviour).
        let resized = match self.set_size_inner(pre_cols, pre_rows, prior_idx, true) {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("could not restore pre-lease size {pre_cols}x{pre_rows} at upgrade cut: {e}");
                crate::log(&format!("terminal {}: {msg}", self.tref.id));
                self.reg.errors.record("restore_failed", Some(&self.tref.id), msg);
                None
            }
        };
        self.demote_owners(None, Some("upgrade"));
        if let Some(j) = prior_idx {
            self.reinstate_owner(j);
        }
        self.update_counts();
        self.owner_seq += 1;
        self.state_ver += 1;
        let owner = self.current_owner();
        self.legacy_event_all(
            false,
            &Event::Owner { owner, owner_seq: Some(self.owner_seq), reason: Some("upgrade".into()) },
        );
        self.emit_state_all(false, Some(StateReason::Upgrade));
        if let Some(r) = resized {
            self.announce_size(r);
        }
    }

    /// Demotes the owner (unless it is `except`) to an `attach` subscriber, which is lossy:
    /// a wedged owner stops holding the PTY back the moment someone takes the terminal.
    /// It hears so in a `role` event (carrying `reason` when set, e.g. `"upgrade"` at cut).
    fn demote_owners(&mut self, except: Option<usize>, reason: Option<&str>) {
        for j in 0..self.subs.len() {
            if Some(j) != except && self.subs[j].role == Role::Own {
                let s = &mut self.subs[j];
                s.role = Role::Attach;
                s.flow = Flow::Lossy;
                s.shared.paused.store(false, SeqCst);
                self.legacy_event_to(j, true, &Event::Role { role: Role::Attach, reason: reason.map(str::to_owned) });
            }
        }
    }

    /// Puts the emulator and the PTY at `cols` x `rows`, as one step at one point in the byte
    /// stream, and tells nobody yet (`announce_size` does). `Ok(None)`: it is that size already.
    /// `Err`: the emulator could not take the size, and nothing changed: the caller answers its
    /// request with the error, never `ok`. `owner` is the subscription that owns the terminal
    /// once the request is done (`None`: one about to be made), which may not be the owner yet.
    fn set_size(&mut self, cols: u16, rows: u16, owner: Option<usize>) -> Result<Option<Resized>, String> {
        self.set_size_inner(cols, rows, owner, false)
    }

    fn set_size_inner(
        &mut self,
        cols: u16,
        rows: u16,
        owner: Option<usize>,
        drain_during_cut: bool,
    ) -> Result<Option<Resized>, String> {
        let (old_cols, old_rows) = self.cols_rows();
        if (old_cols, old_rows) == (cols, rows) {
            return Ok(None);
        }
        // Bytes the program wrote before the resize were written at the old size: read them
        // first. A blocking owner that is behind stops the reads (`reading`), but only the one
        // that stays the owner: one this request demotes stops holding the terminal back in the
        // same step, and the bytes waiting behind it in the PTY are still the old size's.
        let held_back = owner.is_some_and(|i| {
            let s = &self.subs[i];
            s.flow == Flow::Block && s.shared.paused.load(SeqCst)
        });
        if !self.eof && (!self.cut || drain_during_cut) && self.master.is_some() && !held_back {
            // Until the PTY is empty, or a bound: a program that writes as fast as it is read
            // never leaves it empty, and has no last old-size byte to wait for. Without the
            // bound this loop ran for as long as such a program kept up (a `yes`: 22 MB into one
            // take), every byte of it queued for subscribers whatever their limits, and no other
            // request of the terminal's served meanwhile.
            let mut buf = vec![0u8; READ_CHUNK];
            let until = self.seq + PRE_RESIZE_MAX;
            while self.seq < until && self.read_once(&mut buf) == Some(true) {}
        }
        let sb_before = self.term.scrollback_rows().unwrap_or(0);
        let alt = self.modes.alt;
        let (_, _, cw, ch) = self.fx.size.get();
        let refused =
            |why: String| format!("the emulator could not resize to {cols}x{rows}: {why}; still {old_cols}x{old_rows}");
        #[cfg(feature = "test-hooks")]
        if self.reg.cfg.test_hooks
            && ((cols, rows) == TEST_RESIZE_FAILS
                || std::env::var_os("G3D_TERMD_TEST_RESIZE_FAIL_FILE")
                    .is_some_and(|p| std::path::Path::new(&p).exists()))
        {
            self.flush_cells(false);
            return Err(refused("test hook".into()));
        }
        if let Err(e) = self.term.resize(cols, rows, cw, ch) {
            crate::log(&format!("terminal {}: resize {cols}x{rows}: {e}", self.tref.id));
            self.flush_cells(false);
            return Err(refused(e.to_string()));
        }
        self.cells_dirty = false;
        if let Some(c) = &mut self.cells {
            c.invalidate();
        }
        for s in &mut self.subs {
            if s.mode == Mode::Cells {
                s.cells_frame_id = 0;
                s.cells_baseline.reset();
            }
        }
        if let Some(m) = &self.master {
            let _ = rustix::termios::tcsetwinsize(m, spawn::winsize(cols, rows));
        }
        self.fx.size.set((cols, rows, cw, ch));
        {
            let mut info = self.tref.info.lock().unwrap();
            info.cols = cols;
            info.rows = rows;
        }
        // Growing width or height on the primary screen while scrollback is non-empty pulls
        // history rows onto the active grid that a zero-scrollback (or late) raw viewer never
        // held: `announce_size` follows `size` with a live repaint at the same `seq`.
        let pulled_scrollback = !alt && sb_before > 0 && (cols > old_cols || rows > old_rows);
        Ok(Some(Resized { cols, rows, pulled_scrollback }))
    }

    /// Clears every scrolled-back view and returns which subscriptions had one, so `Take` and
    /// `Release` can publish the reset `view: 0` before replying while still queuing `EVENT size`
    /// and live repaints after the reply and `EVENT owner`.
    fn clear_views(&mut self) -> Vec<bool> {
        self.subs.iter_mut().map(|s| s.view.take().is_some()).collect()
    }

    /// Tells every subscriber of a resize `set_size` made: the `size` event at its `seq`, then a
    /// live repaint for a subscriber that was scrolled back and, when the resize pulled scrollback
    /// onto the screen, for every raw one.
    fn announce_size(&mut self, r: Resized) {
        let cleared = self.clear_views();
        self.announce_size_cleared(r, &cleared);
    }

    fn announce_size_cleared(&mut self, r: Resized, cleared: &[bool]) {
        self.announce_size_cleared_range(0..self.subs.len(), r, cleared);
    }

    fn announce_size_cleared_range(&mut self, range: std::ops::Range<usize>, r: Resized, cleared: &[bool]) {
        debug_assert_eq!(cleared.len(), range.end - range.start);
        self.legacy_event_range(range.clone(), false, &Event::Size { cols: r.cols, rows: r.rows, seq: self.seq });
        let mut cells_subs: Vec<usize> = Vec::new();
        for (offset, i) in range.enumerate() {
            let had_view = cleared.get(offset).copied().unwrap_or(false);
            match self.subs[i].mode {
                Mode::Cells => cells_subs.push(i),
                Mode::Raw if had_view || r.pulled_scrollback => self.push_live_repaint(i, 0),
                _ => {}
            }
        }
        if !cells_subs.is_empty() {
            self.push_live_cells_full_indices(&cells_subs);
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        let Cmd { conn, out, req, op, mut done } = cmd;
        let ok = self.handle_op(conn, &out, req, op, &mut done);
        if !self.done {
            #[cfg(feature = "test-hooks")]
            if req != 0 {
                self.test_hold_before_publish_subs();
            }
            self.publish_subs();
            self.publish_flow();
        }
        if let Some(d) = done {
            let _ = d.send(ok);
        }
    }

    fn handle_op(
        &mut self,
        conn: ConnId,
        out: &Arc<ConnOut>,
        req: u64,
        op: TermOp,
        done: &mut Option<oneshot::Sender<bool>>,
    ) -> bool {
        let handle = self.tref.handle;
        match op {
            TermOp::Subscribe { sub: s, client, conn_suspended, frame_acks } => {
                if self.sub_index(conn).is_some() {
                    self.reply_err_published(
                        out,
                        req,
                        code::ALREADY_SUBSCRIBED,
                        format!("already subscribed to {}", self.tref.id),
                    );
                    return false;
                }
                if s.mode == Mode::Cells && s.flow == Some(Flow::Block) {
                    self.reply_err_published(
                        out,
                        req,
                        code::BAD_REQUEST,
                        "mode \"cells\" uses sliding-window ack pacing and does not accept flow \"block\"",
                    );
                    return false;
                }
                if s.flow == Some(Flow::Block) && s.role != Role::Own {
                    self.reply_err_published(
                        out,
                        req,
                        code::BAD_REQUEST,
                        "only role \"own\" may ask for flow \"block\"",
                    );
                    return false;
                }
                let pace_hz = match s.pace_hz {
                    Some(hz) => match validate_pace_hz(hz) {
                        Ok(v) => v,
                        Err(msg) => {
                            self.reply_err_published(out, req, code::BAD_REQUEST, msg);
                            return false;
                        }
                    },
                    None => DEFAULT_PACE_HZ,
                };
                let handle_suspended = s.suspended == Some(true);
                let is_suspended = handle_suspended || conn_suspended;
                let flow = effective_flow(s.mode, s.role, s.flow, is_suspended);
                let if_vacant = s.if_vacant == Some(true);
                let transient = s.transient == Some(true);
                if s.role != Role::Own && (if_vacant || transient || s.lease.is_some()) {
                    self.reply_err_published(
                        out,
                        req,
                        code::BAD_REQUEST,
                        "if_vacant, transient and lease require role \"own\"",
                    );
                    return false;
                }
                if !transient && s.lease.is_some() {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "lease requires transient: true");
                    return false;
                }
                if let Some(vp) = s.viewport
                    && !valid_size(vp.cols, vp.rows)
                {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "viewport cols and rows must be 1 to 4096");
                    return false;
                }
                let size = match (s.cols, s.rows) {
                    (Some(c), Some(r)) if s.role == Role::Own => {
                        if !valid_size(c, r) {
                            self.reply_err_published(out, req, code::BAD_REQUEST, "cols and rows must be 1 to 4096");
                            return false;
                        }
                        Some((c, r))
                    }
                    (None, None) => None,
                    (Some(_), Some(_)) => {
                        self.reply_err_published(
                            out,
                            req,
                            code::NOT_OWNER,
                            "only role \"own\" sets the size at subscribe",
                        );
                        return false;
                    }
                    _ => {
                        self.reply_err_published(out, req, code::BAD_REQUEST, "give both cols and rows, or neither");
                        return false;
                    }
                };
                if self.cut && transient {
                    self.reply_err_published(out, req, code::BUSY, "termd is upgrading; transient subscribe after it");
                    return false;
                }
                let generation = self.reg.hold.welcome.generation;
                let is_recall = s.role == Role::Own && transient && self.matches_last_lease(s.lease.as_deref());
                let cur_owner = self.owner_index();
                // Check `if_vacant` BEFORE `set_size` so a refused subscribe never touches the PTY size.
                if s.role == Role::Own
                    && if_vacant
                    && let Some(oi) = cur_owner
                    && !(is_recall && self.recall_allows_owner(self.subs[oi].conn))
                {
                    let info = self.owner_info(oi);
                    self.reply_owned_published(out, req, info);
                    return false;
                }
                let old_size = self.cols_rows();
                // The resize comes before mutating ownership because it can fail, and then nothing
                // may have changed: no owner demoted, no lease touched, no subscription made.
                let resized = match size.map(|(c, r)| self.set_size(c, r, None)).transpose() {
                    Ok(r) => r.flatten(),
                    Err(e) => {
                        self.reply_err_published(out, req, code::TOO_LARGE, e);
                        return false;
                    }
                };
                // The old owner hears `role`, then existing subscribers hear `owner`, then `size`
                // (or, for `state_events: true` handles, one `EVENT state` strictly before any
                // resize `REPAINT`). The new subscriber joins after the resize: its reply,
                // initial `EVENT state` / `REPAINT`, and `send_state` carry the new size and owner.
                let state_events = s.state_events == Some(true);
                let old_len = self.subs.len();
                if s.role == Role::Own {
                    if transient {
                        let (token, pre_lease_size, prior_owner) = if is_recall {
                            let ll = self.last_lease.take().expect("checked");
                            (ll.token, ll.pre_lease_size, ll.prior_owner.filter(|&p| p != conn))
                        } else if let Some(prev) = self.lease.take() {
                            self.last_lease = None;
                            (random_lease_token(), prev.pre_lease_size, prev.prior_owner.filter(|&p| p != conn))
                        } else {
                            self.last_lease = None;
                            (random_lease_token(), old_size, cur_owner.map(|oi| self.subs[oi].conn))
                        };
                        self.demote_owners(None, None);
                        self.lease = Some(ActiveLease { token, owner: conn, pre_lease_size, prior_owner, generation });
                    } else {
                        self.lease = None;
                        self.last_lease = None;
                        self.demote_owners(None, None);
                    }
                    self.owner_seq += 1;
                    self.state_ver += 1;
                }
                let cleared_views = resized.as_ref().map(|_| self.clear_views());
                self.subs.push(Sub {
                    conn,
                    client,
                    out: out.clone(),
                    shared: Arc::new(SubShared::new(self.wake.clone())),
                    role: s.role,
                    mode: s.mode,
                    flow,
                    want_flow: s.flow,
                    viewport: s.viewport,
                    view: None,
                    sent_end: self.seq,
                    lag: None,
                    mouse: None,
                    state_events,
                    handle_suspended,
                    conn_suspended,
                    pending_history_rows: if is_suspended && s.mode == Mode::Raw {
                        s.history_rows.unwrap_or(0)
                    } else {
                        0
                    },
                    cells_frame_id: 0,
                    cells_baseline: crate::cells::CellsBaseline::default(),
                    cells_inflight_window: if s.mode == Mode::Cells && !is_suspended {
                        CELLS_INFLIGHT_WINDOW
                    } else {
                        0
                    },
                    cells_frame_acks: frame_acks,
                    cells_pace: PaceBucket::new(pace_hz, self.pace_now()),
                    cells_drop_hold: false,
                    cells_sync_epoch: 0,
                });
                let i = old_len;
                // Publish `TermInfo.owner` and counts before queuing events so a subscriber that
                // calls `list` upon receiving the event sees the new owner.
                self.update_counts();
                if s.role == Role::Own {
                    let new_owner = self.current_owner();
                    self.legacy_event_range(
                        0..i,
                        false,
                        &Event::Owner { owner: new_owner, owner_seq: Some(self.owner_seq), reason: None },
                    );
                    let reason = Some(if is_recall { StateReason::Recall } else { StateReason::Take });
                    self.emit_state_range(0..i, false, reason);
                }
                if let (Some(r), Some(cleared)) = (resized, cleared_views) {
                    self.announce_size_cleared_range(0..i, r, &cleared);
                }
                let (cols, rows) = self.cols_rows();
                let (reply_transient, reply_gen, reply_lease) = if s.role == Role::Own {
                    match &self.lease {
                        Some(l) => (Some(true), Some(l.generation), Some(l.token.clone())),
                        None => (Some(false), Some(generation), None),
                    }
                } else {
                    (None, None, None)
                };
                self.reply_ok_published(
                    out,
                    req,
                    &SubscribeReply {
                        handle,
                        role: s.role,
                        seq: self.seq,
                        cols,
                        rows,
                        transient: reply_transient,
                        generation: reply_gen,
                        lease: reply_lease,
                        owner_seq: Some(self.owner_seq),
                        created_at: Some(self.created_at),
                    },
                );
                if state_events {
                    self.emit_initial_state_to(i);
                    if matches!(s.mode, Mode::Raw | Mode::Cells) && !is_suspended {
                        self.push_live_repaint(i, s.history_rows.unwrap_or(0));
                    }
                } else if !is_suspended {
                    if matches!(s.mode, Mode::Raw | Mode::Cells) {
                        self.push_live_repaint(i, s.history_rows.unwrap_or(0));
                    }
                    self.send_state(i);
                }
                true
            }
            TermOp::Unsubscribe => match self.sub_index(conn) {
                Some(i) => {
                    let was_owner = self.subs[i].role == Role::Own;
                    let ended_paste = self.take_ended_paste(conn, "its writer unsubscribed", true);
                    // Answer other connections' held `sync`s right after paste teardown and before
                    // writer/lease cleanup so they hear `SyncReply` at the pre-cleanup `seq` and
                    // strictly ahead of `EVENT writer`/`role`/`owner`/`size`. A `status` right
                    // after that `SyncReply` may briefly still list the leaving subscriber; the
                    // other connection's `sync` orders input, not this client's subscription.
                    self.reply_syncs_published(&ended_paste.other_syncs);
                    self.release_mouse_grab_for(conn, i);
                    self.clear_prior_owner(conn);
                    self.subs.remove(i);
                    self.maybe_drop_cells_tracker();
                    let writer_cleared = self.clear_last_writer_of_inner(conn);
                    if let Some(l) = self.lease.take_if(|l| l.owner == conn) {
                        self.restore_lease_on_leave(l);
                    } else {
                        self.update_counts();
                        if was_owner {
                            self.owner_seq += 1;
                            self.state_ver += 1;
                            self.legacy_event_all(
                                false,
                                &Event::Owner { owner: None, owner_seq: Some(self.owner_seq), reason: None },
                            );
                            self.emit_state_all(false, Some(StateReason::Release));
                        } else if writer_cleared {
                            self.state_ver += 1;
                            self.emit_state_all(false, None);
                        }
                    }
                    self.reply_ended_paste_own(ended_paste, true);
                    self.reply_ok_published(out, req, &Empty {});
                    true
                }
                None => {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    false
                }
            },
            TermOp::Detach => {
                if let Some(i) = self.sub_index(conn) {
                    let was_owner = self.subs[i].role == Role::Own;
                    let ended_paste = self.take_ended_paste(conn, "its writer's connection closed", false);
                    // Same order as `Unsubscribe`: answer other connections' held `sync`s before
                    // writer/lease cleanup events (their `sync` orders input, not this sub).
                    self.reply_syncs_published(&ended_paste.other_syncs);
                    self.release_mouse_grab_for(conn, i);
                    self.clear_prior_owner(conn);
                    self.subs.remove(i);
                    self.maybe_drop_cells_tracker();
                    let writer_cleared = self.clear_last_writer_of_inner(conn);
                    if let Some(l) = self.lease.take_if(|l| l.owner == conn) {
                        self.restore_lease_on_leave(l);
                    } else {
                        self.update_counts();
                        if was_owner {
                            self.owner_seq += 1;
                            self.state_ver += 1;
                            self.legacy_event_all(
                                false,
                                &Event::Owner { owner: None, owner_seq: Some(self.owner_seq), reason: None },
                            );
                            self.emit_state_all(false, Some(StateReason::Release));
                        } else if writer_cleared {
                            self.state_ver += 1;
                            self.emit_state_all(false, None);
                        }
                    }
                    self.reply_ended_paste_own(ended_paste, false);
                }
                true
            }
            TermOp::Take(tk) => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                if self.subs[i].role == Role::Watch {
                    self.reply_err_published(out, req, code::READ_ONLY, "a watch subscription can't take the terminal");
                    return false;
                }
                let if_vacant = tk.if_vacant == Some(true);
                let transient = tk.transient == Some(true);
                let recall_only = tk.recall == Some(true);
                if !transient && tk.lease.is_some() {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "lease requires transient: true");
                    return false;
                }
                if recall_only && (!transient || tk.lease.is_none()) {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "recall requires transient: true and lease");
                    return false;
                }
                let size = match (tk.cols, tk.rows) {
                    (Some(c), Some(r)) if valid_size(c, r) => Some((c, r)),
                    (None, None) => None,
                    _ => {
                        self.reply_err_published(
                            out,
                            req,
                            code::BAD_REQUEST,
                            "cols and rows must both be 1 to 4096, or both absent",
                        );
                        return false;
                    }
                };
                if self.cut && transient {
                    self.reply_err_published(out, req, code::BUSY, "termd is upgrading; transient take after it");
                    return false;
                }
                let already_owner = self.subs[i].role == Role::Own;
                let already_transient = self.lease.as_ref().is_some_and(|l| l.owner == conn);
                if already_owner && !already_transient && transient {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "already durable owner; release first");
                    return false;
                }
                let generation = self.reg.hold.welcome.generation;
                let is_recall = !already_owner && transient && self.matches_last_lease(tk.lease.as_deref());
                // Check recall-only BEFORE `if_vacant` and `set_size` so a non-matching recall
                // always refuses `no_lease` without touching PTY size, ownership, or events.
                if recall_only && !is_recall {
                    self.reply_err_published(
                        out,
                        req,
                        code::NO_LEASE,
                        format!("no matching lease to recall on {}", self.tref.id),
                    );
                    return false;
                }
                let other_owner =
                    self.subs.iter().enumerate().find(|&(j, s)| j != i && s.role == Role::Own).map(|(j, _)| j);
                // Check `if_vacant` BEFORE `set_size` so a refused take never touches the PTY size.
                if if_vacant
                    && !already_owner
                    && let Some(oi) = other_owner
                    && !(is_recall && self.recall_allows_owner(self.subs[oi].conn))
                {
                    let info = self.owner_info(oi);
                    self.reply_owned_published(out, req, info);
                    return false;
                }
                let before_owner = self.current_owner();
                let old_size = self.cols_rows();
                // A take that can't have its size is no take: the owner and lease stay as they were.
                let resized = match size.map(|(c, r)| self.set_size(c, r, Some(i))).transpose() {
                    Ok(r) => r.flatten(),
                    Err(e) => {
                        self.reply_err_published(out, req, code::TOO_LARGE, e);
                        return false;
                    }
                };
                // The old owner hears `role`, then `owner` (when ownership changed), then `size`;
                // the taker gets its reply, then `owner`, then `size`.
                if already_owner && already_transient && transient {
                    // Self re-take while holding a transient lease keeps its pre_lease_size,
                    // prior_owner and token intact.
                    self.make_owner(i);
                } else if transient {
                    let (token, pre_lease_size, prior_owner) = if is_recall {
                        let ll = self.last_lease.take().expect("checked");
                        (ll.token, ll.pre_lease_size, ll.prior_owner.filter(|&p| p != conn))
                    } else if let Some(prev) = self.lease.take() {
                        self.last_lease = None;
                        (random_lease_token(), prev.pre_lease_size, prev.prior_owner.filter(|&p| p != conn))
                    } else {
                        self.last_lease = None;
                        (random_lease_token(), old_size, other_owner.map(|oi| self.subs[oi].conn))
                    };
                    self.make_owner(i);
                    self.lease = Some(ActiveLease { token, owner: conn, pre_lease_size, prior_owner, generation });
                } else {
                    self.lease = None;
                    self.last_lease = None;
                    self.make_owner(i);
                }
                self.update_counts();
                let after_owner = self.current_owner();
                let owner_changed = after_owner != before_owner;
                let state_changed = owner_changed || resized.is_some();
                if owner_changed {
                    self.owner_seq += 1;
                }
                if state_changed {
                    self.state_ver += 1;
                }
                let (cols, rows) = self.cols_rows();
                let (reply_transient, reply_lease) = match &self.lease {
                    Some(l) => (true, Some(l.token.clone())),
                    None => (false, None),
                };
                let cleared_views = resized.as_ref().map(|_| self.clear_views());
                self.reply_ok_published(
                    out,
                    req,
                    &TakeReply {
                        role: Role::Own,
                        cols: Some(cols),
                        rows: Some(rows),
                        transient: Some(reply_transient),
                        generation: Some(generation),
                        lease: reply_lease,
                        owner_seq: Some(self.owner_seq),
                    },
                );
                if owner_changed {
                    self.legacy_event_all(
                        false,
                        &Event::Owner { owner: after_owner, owner_seq: Some(self.owner_seq), reason: None },
                    );
                }
                if state_changed {
                    let reason =
                        owner_changed.then_some(if is_recall { StateReason::Recall } else { StateReason::Take });
                    self.emit_state_all(false, reason);
                }
                if let (Some(r), Some(cleared)) = (resized, cleared_views) {
                    self.announce_size_cleared(r, &cleared);
                }
                true
            }
            TermOp::Release { restore } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                if self.subs[i].role != Role::Own {
                    self.reply_err_published(out, req, code::NOT_OWNER, "only the owner can release ownership");
                    return false;
                }
                if let Some(sz) = restore
                    && !valid_size(sz.cols, sz.rows)
                {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "restore cols and rows must be 1 to 4096");
                    return false;
                }
                if self.cut {
                    self.reply_err_published(out, req, code::BUSY, "termd is upgrading; release after it");
                    return false;
                }
                let is_transient = self.lease.as_ref().is_some_and(|l| l.owner == conn);
                let prior_idx = if is_transient {
                    self.prior_owner_index(self.lease.as_ref().unwrap().prior_owner, conn)
                } else {
                    None
                };
                let target_size = restore
                    .map(|sz| (sz.cols, sz.rows))
                    .or_else(|| is_transient.then(|| self.lease.as_ref().unwrap().pre_lease_size));
                // Restore size before mutating ownership: on `too_large` the caller keeps ownership.
                let resized = match target_size.map(|(c, r)| self.set_size(c, r, prior_idx)).transpose() {
                    Ok(r) => r.flatten(),
                    Err(e) => {
                        self.reply_err_published(out, req, code::TOO_LARGE, e);
                        return false;
                    }
                };
                {
                    let s = &mut self.subs[i];
                    s.role = Role::Attach;
                    s.flow = Flow::Lossy;
                    s.shared.paused.store(false, SeqCst);
                }
                self.lease = None;
                self.last_lease = None;
                let (cols, rows) = self.cols_rows();
                if let Some(j) = prior_idx {
                    self.reinstate_owner(j);
                }
                self.update_counts();
                self.owner_seq += 1;
                self.state_ver += 1;
                let after_owner = self.current_owner();
                let cleared_views = resized.as_ref().map(|_| self.clear_views());
                self.reply_ok_published(
                    out,
                    req,
                    &ReleaseReply { role: Role::Attach, cols, rows, owner_seq: Some(self.owner_seq) },
                );
                self.legacy_event_all(
                    false,
                    &Event::Owner { owner: after_owner, owner_seq: Some(self.owner_seq), reason: None },
                );
                self.emit_state_all(false, Some(StateReason::Release));
                if let (Some(r), Some(cleared)) = (resized, cleared_views) {
                    self.announce_size_cleared(r, &cleared);
                }
                true
            }
            TermOp::Viewport { cols, rows } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                if !valid_size(cols, rows) {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "viewport cols and rows must be 1 to 4096");
                    return false;
                }
                let new_vp = Some(Size { cols, rows });
                let changed = self.subs[i].viewport != new_vp;
                self.subs[i].viewport = new_vp;
                self.reply_ok_published(out, req, &Empty {});
                if changed {
                    self.state_ver += 1;
                    self.emit_state_to(i, false, None);
                }
                true
            }
            TermOp::Sync => {
                if self.sub_index(conn).is_none() {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                }
                if let Some(p) = self.pasting.as_mut() {
                    let queue_in_held = p.has_held_for(conn);
                    let queue_in_waiting = !queue_in_held && p.conn == conn && p.waiting.is_some();
                    if queue_in_held || queue_in_waiting {
                        if p.pending_syncs_for(conn) >= MAX_PENDING_SYNCS_PER_CONN {
                            self.reply_err_published(
                                out,
                                req,
                                code::BUSY,
                                "too many pending sync requests on this terminal",
                            );
                            return false;
                        }
                        let pending = PendingSync { conn, out: out.clone(), req };
                        if queue_in_held {
                            p.held.push_back(HeldItem::Sync(pending));
                        } else {
                            p.waiting.as_mut().expect("checked").syncs.push(pending);
                        }
                        return true;
                    }
                }
                let seq = self.seq;
                self.reply_ok_published(out, req, &SyncReply { seq });
                true
            }
            TermOp::Suspend { suspended } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                let was = self.subs[i].is_suspended();
                self.subs[i].handle_suspended = suspended;
                self.apply_suspend(i, was);
                self.reply_ok_published(out, req, &Empty {});
                true
            }
            TermOp::SuspendConn { suspended } => {
                if let Some(i) = self.sub_index(conn) {
                    let was = self.subs[i].is_suspended();
                    self.subs[i].conn_suspended = suspended;
                    self.apply_suspend(i, was);
                }
                true
            }
            TermOp::SetPace { hz } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                let now = self.pace_now();
                self.subs[i].cells_pace.set_hz(hz, now);
                self.reply_ok_published(out, req, &Empty {});
                true
            }
            TermOp::SetPaceConn { hz } => {
                if let Some(i) = self.sub_index(conn) {
                    let now = self.pace_now();
                    self.subs[i].cells_pace.set_hz(hz, now);
                }
                true
            }
            TermOp::Resize { cols, rows } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                if self.subs[i].role != Role::Own {
                    self.reply_err_published(out, req, code::NOT_OWNER, "only the owner resizes; use take");
                    return false;
                }
                if !valid_size(cols, rows) {
                    self.reply_err_published(out, req, code::BAD_REQUEST, "cols and rows must be 1 to 4096");
                    return false;
                }
                if self.cut {
                    self.reply_err_published(out, req, code::BUSY, "termd is upgrading; resize after it");
                    return false;
                }
                match self.set_size(cols, rows, Some(i)) {
                    Ok(resized) => {
                        // Any explicit resize invalidates an inert `last_lease`; an active
                        // transient lease's `pre_lease_size` and `prior_owner` stay intact.
                        self.last_lease = None;
                        if let Some(r) = resized {
                            self.state_ver += 1;
                            let cleared = self.clear_views();
                            self.emit_state_all(false, None);
                            self.announce_size_cleared(r, &cleared);
                        }
                        self.reply_ok_published(out, req, &Empty {});
                        true
                    }
                    Err(e) => {
                        self.reply_err_published(out, req, code::TOO_LARGE, e);
                        false
                    }
                }
            }
            TermOp::Repaint { history_rows } => {
                let Some(i) = self.sub_index(conn) else {
                    self.reply_err_published(
                        out,
                        req,
                        code::NOT_SUBSCRIBED,
                        format!("not subscribed to handle {handle}"),
                    );
                    return false;
                };
                if !matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
                    self.reply_err_published(out, req, code::UNSUPPORTED, "repaint needs mode \"raw\" or \"cells\"");
                    return false;
                }
                self.reply_ok_published(out, req, &Empty {});
                if self.subs[i].is_suspended() {
                    if self.subs[i].mode == Mode::Raw {
                        self.subs[i].pending_history_rows = self.subs[i].pending_history_rows.max(history_rows);
                    }
                } else if let Some(top) = self.view_top(i) {
                    self.push_view_repaint(i, top);
                } else {
                    self.push_live_repaint(i, history_rows);
                }
                true
            }
            TermOp::View { delta, live } => self.view(conn, out, req, delta, live),
            TermOp::Capture(c) => {
                let (history_rows, unwrap) = (c.history_rows.unwrap_or(0), c.unwrap.unwrap_or(false));
                // The reply is measured as it goes on the wire, as JSON: `max_frame` bounds the
                // payload, and the text grows in it (an ESC is six bytes, a quote two), so a
                // styled capture under the limit as text can be over it as a frame, which a
                // client must refuse by closing the connection.
                if c.format == Some(CaptureFormat::Grid) {
                    match repaint::capture_grid_reply_frame(
                        &self.term,
                        req,
                        history_rows,
                        unwrap,
                        frame::DEFAULT_MAX_FRAME,
                    ) {
                        Ok(frame) => {
                            self.reply_frame_published(out, frame);
                            true
                        }
                        Err(repaint::GridError::TooLarge { asked, read, bytes, max }) => {
                            let msg = format!(
                                "{asked} rows are over max_frame ({max} B) as a reply: the first {read} were {bytes} B \
                                 already; ask for fewer rows"
                            );
                            self.reply_err_published(out, req, code::TOO_LARGE, msg);
                            false
                        }
                        Err(repaint::GridError::Engine(e)) => {
                            crate::log(&format!("terminal {}: a grid capture failed reading {e}", self.tref.id));
                            self.reply_err_published(out, req, code::ENGINE_FAILED, format!("reading {e}"));
                            false
                        }
                    }
                } else {
                    let vt = c.format == Some(CaptureFormat::Vt);
                    let (text, rows) = repaint::capture(&self.term, vt, history_rows, unwrap);
                    let body = CaptureReply { text, rows };
                    self.reply_checked_published(out, req, &body, rows, || format!("{} B of text", body.text.len()))
                }
            }
            TermOp::Input(bytes) => {
                let err = |code: &str, msg: String| {
                    out.frame(frame::encode_json(ty::EVENT, handle, &Event::Error { code: code.into(), message: msg }));
                };
                let i = match self.writer(conn, "INPUT") {
                    Ok(i) => i,
                    Err((code, msg)) => {
                        err(code, msg);
                        return false;
                    }
                };
                #[cfg(feature = "test-hooks")]
                {
                    if self.reg.cfg.test_hooks && bytes == TEST_PANIC_INPUT {
                        panic!("test hook: panic requested by INPUT");
                    }
                    if self.reg.cfg.test_hooks && bytes == TEST_WEDGE_INPUT {
                        crate::server::WEDGED.store(true, SeqCst);
                        crate::log("test hook: the heartbeat stops");
                        return true;
                    }
                }
                match self.write_input(i, &bytes) {
                    Ok(()) => {
                        if !is_focus_only(&bytes) {
                            self.note_writer(i);
                        }
                        true
                    }
                    Err((code, msg)) => {
                        err(code, msg);
                        false
                    }
                }
            }
            TermOp::Key(spec) => {
                let i = match self.writer(conn, "key") {
                    Ok(i) => i,
                    Err((code, msg)) => {
                        self.reply_err_published(out, req, code, msg);
                        return false;
                    }
                };
                if self.keyboard.is_none() {
                    match Keyboard::new() {
                        Ok(k) => self.keyboard = Some(k),
                        Err(e) => {
                            self.reply_err_published(out, req, code::UNSUPPORTED, e);
                            return false;
                        }
                    }
                }
                let Some(kb) = self.keyboard.as_mut() else { unreachable!("made above") };
                let bytes = match kb.encode(&self.term, &spec) {
                    Ok(b) => b,
                    Err(e) => {
                        self.reply_err_published(out, req, code::BAD_REQUEST, e);
                        return false;
                    }
                };
                if bytes.is_empty() {
                    self.reply_ok_published(out, req, &WrittenReply { written: 0 });
                    return true;
                }
                match self.write_input(i, &bytes) {
                    Ok(()) => {
                        let writer_ev = self.record_writer(i);
                        self.reply_ok_published(out, req, &WrittenReply { written: bytes.len() as u64 });
                        if let Some(w) = writer_ev {
                            self.emit_writer_changed(w);
                        }
                        true
                    }
                    Err((code, msg)) => {
                        self.reply_err_published(out, req, code, msg);
                        false
                    }
                }
            }
            TermOp::Mouse(spec) => self.handle_mouse(conn, out, req, &spec),
            TermOp::Paste { text, allow_unsafe, more } => self.paste(conn, out, req, &text, allow_unsafe, !more, done),
            TermOp::Kill { signal, reply } => {
                if self.cut && reply {
                    self.reply_err_published(out, req, code::BUSY, "termd is upgrading; kill after it");
                    return false;
                }
                if reply {
                    self.kill_replies.push((out.clone(), req));
                } else {
                    self.leaving_kill = true;
                }
                if self.killing.is_none() {
                    self.kill(signal);
                }
                // Answered (and `done` completed) once the holder reports the program's end.
                self.pending_done.extend(done.take());
                true
            }
            TermOp::Exited(e) => {
                if self.exit.is_none() {
                    self.exit = Some(e);
                }
                true
            }
            TermOp::Saved { seq, kept } => {
                self.confirmed(seq, kept);
                true
            }
            TermOp::Cut { snapshot } => {
                // 1. Finish paste state (`publish_input`) and mark `self.cut = true` (queues no
                //    frames and reads no PTY, keeping `self.seq` unchanged).
                let cut_paste = self.take_cut_paste();
                self.cut = true;
                // 2. Publish `flow = "paused"` and `subs`, then send `BUSY` and queued `SyncReply`s
                //    strictly ahead of `restore_lease_on_cut`'s events.
                self.reply_cut_paste(cut_paste);
                // 3. Release mouse grab, flush input, and restore any transient lease (still
                //    draining pre-resize PTY bytes before restoring `pre_lease_size`).
                self.release_mouse_grab_on_cut();
                self.flush_input();
                self.restore_lease_on_cut();
                let kind = if snapshot { blob::KIND_SNAPSHOT } else { blob::KIND_VT };
                match self.save(kind, true) {
                    Ok(()) => true,
                    Err(e) => {
                        crate::log(&format!("terminal {}: handoff: {e}", self.tref.id));
                        false
                    }
                }
            }
            TermOp::Resume => {
                self.cut = false;
                self.drain_frame_acks();
                self.flush_cells(false);
                true
            }
        }
    }

    /// One chunk of a paste (`last`: its final one): framed and checked by the whole paste's rules
    /// (paste.rs), then into the input buffer, or held until it has room (the flow control: its
    /// reply, and so the client's next chunk, waits for the program to read).
    #[allow(clippy::too_many_arguments)]
    fn paste(
        &mut self,
        conn: ConnId,
        out: &Arc<ConnOut>,
        req: u64,
        text: &str,
        allow_unsafe: bool,
        last: bool,
        done: &mut Option<oneshot::Sender<bool>>,
    ) -> bool {
        let i = match self.writer(conn, "paste") {
            Ok(i) => i,
            Err((code, msg)) => {
                self.reply_err_published(out, req, code, msg);
                return false;
            }
        };
        if let Some(k) = self.paste_over.iter().position(|(c, ..)| *c == conn) {
            let (_, code, why) = if last { self.paste_over.remove(k) } else { self.paste_over[k].clone() };
            self.reply_err_published(out, req, code, why);
            return false;
        }
        if self.cut {
            self.reply_err_published(
                out,
                req,
                code::BUSY,
                format!("termd is upgrading; the paste into {} is dropped", self.tref.id),
            );
            return false;
        }
        if let Some(p) = &self.pasting
            && p.conn != conn
        {
            self.reply_err_published(
                out,
                req,
                code::BUSY,
                format!("another writer's paste into {} is streaming", self.tref.id),
            );
            return false;
        }
        if self.pasting.is_none() {
            if self.subs[i].view.take().is_some() {
                self.push_live_repaint(i, 0);
            }
            // Query answers waiting go first: the paste's bytes are its own.
            self.flush_replies();
            let bracketed = self.term.mode(VtMode::BRACKETED_PASTE).unwrap_or(false);
            self.pasting = Some(Pasting {
                conn,
                since: status::ms_now(),
                stream: crate::paste::Stream::new(bracketed, allow_unsafe),
                idle: None,
                waiting: None,
                held: VecDeque::new(),
                held_bytes: 0,
            });
        }
        let chunk_res = {
            let p = self.pasting.as_mut().expect("begun above");
            p.idle = None;
            p.stream.chunk(text, last)
        };
        match chunk_res {
            Ok(bytes) => {
                self.tref.stats.in_bytes.fetch_add(bytes.len() as u64, SeqCst);
                let writer_ev = if !text.is_empty() { self.record_writer(i) } else { None };
                self.pasting.as_mut().expect("begun above").waiting =
                    Some(Waiting { bytes, last, out: out.clone(), req, done: done.take(), syncs: Vec::new() });
                self.pump_paste();
                self.publish_input();
                if let Some(w) = writer_ev {
                    self.emit_writer_changed(w);
                }
                true
            }
            Err(r) => {
                let written = self.pasting.as_ref().expect("begun above").stream.written;
                let why = format!(
                    "paste refused: {}{}; allow_unsafe pastes it",
                    r.why,
                    if written > 0 {
                        format!(" ({written} B of it went before, typed and not run)")
                    } else {
                        String::new()
                    }
                );
                self.input.extend_from_slice(&r.close);
                self.release_paste();
                if !last {
                    self.paste_over.push((
                        conn,
                        code::UNSAFE_PASTE,
                        "an earlier chunk of this paste was refused".into(),
                    ));
                }
                self.flush_input();
                self.reply_err_published(out, req, code::UNSAFE_PASTE, why);
                false
            }
        }
    }

    /// Moves the paste's waiting chunk into the input buffer once it has room (or the buffer is
    /// empty: a chunk bigger than the whole buffer still goes), and answers it.
    fn pump_paste(&mut self) {
        let max = self.reg.cfg.input_max;
        let input = self.input.len();
        let Some(p) = self.pasting.as_mut() else { return };
        if !p.waiting.as_ref().is_some_and(|w| input == 0 || input + w.bytes.len() <= max) {
            return;
        }
        let w = p.waiting.take().expect("checked above");
        let written = w.bytes.len() as u64;
        self.input.extend_from_slice(&w.bytes);
        // Update `self.pasting` and flush/publish input stats before replying so an off-owner
        // `status` right after `WrittenReply` sees the post-chunk paste/queue state, while still
        // preserving exact PTY byte order and queuing `WrittenReply` ahead of every `SyncReply`.
        let syncs = if w.last {
            self.finish_paste_state(w.syncs)
        } else {
            p.idle = Some((Instant::now(), status::ms_now()));
            self.flush_input();
            w.syncs
        };
        self.reply_ok_published(&w.out, w.req, &WrittenReply { written });
        self.reply_syncs_published(&syncs);
        if let Some(d) = w.done {
            let _ = d.send(true);
        }
    }

    /// How long until the open paste's writer has been quiet for the paste timeout, if it is
    /// termd's turn to wait for it.
    fn paste_due(&self) -> Option<Duration> {
        let t = self.reg.cfg.paste_timeout;
        let (from, _) = self.pasting.as_ref()?.idle?;
        (!t.is_zero()).then(|| t.saturating_sub(from.elapsed()))
    }

    /// The open paste's writer sent no next chunk within the paste timeout: the paste ends there,
    /// closed, and what was held behind it follows (nginx's `client_body_timeout`, between two
    /// reads of a request body). The writer's later chunks are refused until its last, as a
    /// refused chunk's are.
    fn expire_paste(&mut self) {
        if self.paste_due() != Some(Duration::ZERO) {
            return;
        }
        let conn = self.pasting.as_ref().expect("due").conn;
        let why = format!(
            "the paste into {} ended: its writer sent no next chunk for {:?}",
            self.tref.id, self.reg.cfg.paste_timeout
        );
        crate::log(&format!("terminal {}: {why}", self.tref.id));
        self.reg.errors.record(code::PASTE_TIMEOUT, Some(&self.tref.id), why.clone());
        self.paste_over.push((conn, code::PASTE_TIMEOUT, why));
        self.release_paste();
        self.flush_input();
    }

    /// The paste is over: what was held behind it follows it, then any held `sync`s answer.
    fn release_paste(&mut self) {
        self.release_paste_with(Vec::new());
    }

    /// Ends `self.pasting`, appends its closing bracket and any held input in arrival order,
    /// flushes and publishes input stats, and returns the queued `sync` barriers in order.
    fn finish_paste_state(&mut self, waiting_syncs: Vec<PendingSync>) -> Vec<PendingSync> {
        let Some(mut p) = self.pasting.take() else { return waiting_syncs };
        let close = p.stream.close();
        self.input.extend_from_slice(&close);
        let mut syncs = waiting_syncs;
        for item in p.held.drain(..) {
            match item {
                HeldItem::Bytes { bytes, .. } => self.input.extend_from_slice(&bytes),
                HeldItem::Sync(s) => syncs.push(s),
            }
        }
        self.flush_input();
        syncs
    }

    fn release_paste_with(&mut self, waiting_syncs: Vec<PendingSync>) {
        let syncs = self.finish_paste_state(waiting_syncs);
        self.reply_syncs_published(&syncs);
    }

    /// Tears down a leaving subscriber's paste state and removes its held `sync`s without sending
    /// replies yet, so `Unsubscribe` / `Detach` can remove the subscriber, clear `last_writer`,
    /// and restore any transient lease before any error or `SyncReply` reaches the wire.
    fn take_ended_paste(&mut self, conn: ConnId, why: &str, reply_syncs: bool) -> EndedPaste {
        self.paste_over.retain(|(c, ..)| *c != conn);
        let mut dropped_syncs = Vec::new();
        if let Some(p) = self.pasting.as_mut() {
            let mut idx = 0;
            while idx < p.held.len() {
                if matches!(&p.held[idx], HeldItem::Sync(s) if s.conn == conn) {
                    if let Some(HeldItem::Sync(s)) = p.held.remove(idx)
                        && reply_syncs
                    {
                        dropped_syncs.push(s);
                    }
                } else {
                    idx += 1;
                }
            }
        }
        if !self.pasting.as_ref().is_some_and(|p| p.conn == conn) {
            return EndedPaste { waiting: None, dropped_syncs, other_syncs: Vec::new() };
        }
        let waiting =
            self.pasting.as_mut().and_then(|p| p.waiting.take()).map(|w| (w, format!("the paste ended: {why}")));
        crate::log(&format!("terminal {}: a paste ended unfinished: {why}", self.tref.id));
        let other_syncs = self.finish_paste_state(Vec::new());
        EndedPaste { waiting, dropped_syncs, other_syncs }
    }

    fn reply_ended_paste_own(&mut self, ended: EndedPaste, reply_syncs: bool) {
        if let Some((w, msg)) = ended.waiting {
            self.reply_err_published(&w.out, w.req, code::BAD_REQUEST, msg);
            if reply_syncs {
                self.reply_syncs_err_published(&w.syncs, code::NOT_SUBSCRIBED, "subscription ended");
            }
            if let Some(d) = w.done {
                let _ = d.send(false);
            }
        }
        if reply_syncs {
            self.reply_syncs_err_published(&ended.dropped_syncs, code::NOT_SUBSCRIBED, "subscription ended");
        }
    }

    /// An upgrade's cut during a paste: ends the paste and flushes its bytes and held input
    /// (publishing `stats.paste = None`) without replying yet, so `TermOp::Cut` can set
    /// `self.cut = true` and publish `flow = "paused"` before `BUSY` / `SyncReply` reach the wire
    /// ahead of `restore_lease_on_cut`'s events.
    fn take_cut_paste(&mut self) -> Option<CutPaste> {
        let conn = self.pasting.as_ref()?.conn;
        let why = format!("termd upgraded during the paste into {}; the rest of it is dropped", self.tref.id);
        let mut more = true;
        let mut waiting_syncs = Vec::new();
        let waiting = self.pasting.as_mut().and_then(|p| p.waiting.take()).map(|mut w| {
            more = !w.last;
            waiting_syncs = std::mem::take(&mut w.syncs);
            (w, why.clone())
        });
        if more {
            self.paste_over.push((conn, code::BUSY, why));
        }
        let syncs = self.finish_paste_state(waiting_syncs);
        Some(CutPaste { waiting, syncs })
    }

    fn reply_cut_paste(&mut self, cut: Option<CutPaste>) {
        let Some(cut) = cut else { return };
        if let Some((w, why)) = cut.waiting {
            self.reply_err_published(&w.out, w.req, code::BUSY, why);
            if let Some(d) = w.done {
                let _ = d.send(false);
            }
        }
        self.reply_syncs_published(&cut.syncs);
    }

    /// (1.9, feature `mouse_grab`) Encodes and writes a `mouse` op using subscription `i`'s own
    /// mouse encoder (per-connection `last_cell`) and maintains the timerless pointer grab.
    fn handle_mouse(&mut self, conn: ConnId, out: &ConnOut, req: u64, spec: &mouse::Spec) -> bool {
        use libghostty_vt::mouse::Action;

        let i = match self.writer(conn, "mouse") {
            Ok(i) => i,
            Err((code, msg)) => {
                self.reply_err_published(out, req, code, msg);
                return false;
            }
        };
        let is_wheel = spec.button.is_some_and(mouse::is_wheel_button);
        let non_wheel_press = spec.action == Action::Press && spec.button.is_some() && !is_wheel;

        // If termd already released one or more of `conn`'s buttons (at a cut or a mid-read
        // tracking reset while tracking stayed on), drop `conn`'s stale `move` and `release`
        // requests for those buttons (`written: 0`, even during a cut) until `conn` presses that
        // button again or releases it.
        if let Some(pos) = self.cut_released.iter().position(|cr| cr.conn == conn) {
            match spec.action {
                Action::Motion if spec.button.is_some_and(|b| self.cut_released[pos].buttons.contains(&b)) => {
                    self.reply_ok_published(out, req, &WrittenReply { written: 0 });
                    return true;
                }
                Action::Release if spec.button.is_some_and(|b| self.cut_released[pos].buttons.contains(&b)) => {
                    let btn = spec.button.expect("checked");
                    self.cut_released[pos].buttons.retain(|&b| b != btn);
                    if self.cut_released[pos].buttons.is_empty() {
                        self.cut_released.remove(pos);
                    }
                    self.reply_ok_published(out, req, &WrittenReply { written: 0 });
                    return true;
                }
                _ => {}
            }
        }

        // While another connection holds a grab, drop this connection's Move/Release (`written: 0`)
        // so two pointers never interleave inside one drag; wheel passes through; a non-wheel
        // press takes over below (synthesizing the old connection's release first).
        if let Some(grab) = &self.mouse_grab
            && grab.conn != conn
            && !is_wheel
            && !non_wheel_press
        {
            self.reply_ok_published(out, req, &WrittenReply { written: 0 });
            return true;
        }

        if self.subs[i].mouse.is_none() {
            match Mouse::new() {
                Ok(m) => self.subs[i].mouse = Some(m),
                Err(e) => {
                    self.reply_err_published(out, req, code::UNSUPPORTED, e);
                    return false;
                }
            }
        }
        let (cols, rows, cell_w, cell_h) = self.fx.size.get();
        let geom = mouse::Geometry { cols, rows, cell_w, cell_h };
        let tracking = self.term.is_mouse_tracking().unwrap_or(false);
        let bytes = match self.subs[i].mouse.as_mut().expect("made above").encode(&self.term, geom, spec) {
            Ok(b) => b,
            Err(e) => {
                self.reply_err_published(out, req, code::BAD_REQUEST, e);
                return false;
            }
        };

        // Takeover: another connection holds the grab and this connection's non-wheel press
        // produced bytes -> synthesize the old connection's release(s) first, atomically checked
        // against `self.cut` and `input_max`.
        let taking_over = non_wheel_press
            && tracking
            && !bytes.is_empty()
            && self.mouse_grab.as_ref().is_some_and(|g| g.conn != conn);
        if taking_over {
            if self.cut {
                self.reply_err_published(
                    out,
                    req,
                    code::BUSY,
                    format!("termd is upgrading; {} B of input to {} dropped", bytes.len(), self.tref.id),
                );
                return false;
            }
            let old_conn = self.mouse_grab.as_ref().expect("checked").conn;
            let old_sub = self.sub_index(old_conn);
            let synth = self.encode_active_grab_releases(geom, old_sub);
            let held = self.pasting.as_ref().map_or(0, |p| p.held_bytes);
            if self.input.len() + held + synth.len() + bytes.len() > self.reg.cfg.input_max {
                let msg = format!(
                    "{} has {} B of unread input; {} B refused",
                    self.tref.id,
                    self.input.len() + held,
                    synth.len() + bytes.len()
                );
                self.reg.errors.record(code::INPUT_FULL, Some(&self.tref.id), msg.clone());
                self.reply_err_published(out, req, code::INPUT_FULL, msg);
                return false;
            }
            self.push_grab_bytes(old_conn, &synth);
            self.mouse_grab = None;
        }

        // Accept a real release for a button currently held in `mouse_grab` even past `input_max`:
        // overshoot is strictly bounded to one release per held button (a few bytes) because the
        // button is removed from `held_buttons` immediately below.
        let held_grab_release = spec.action == Action::Release
            && spec.button.is_some_and(|btn| {
                self.mouse_grab.as_ref().is_some_and(|g| g.conn == conn && g.held_buttons.contains(&btn))
            });
        if !bytes.is_empty()
            && let Err((code, msg)) = self.write_input_inner(i, &bytes, held_grab_release)
        {
            self.reply_err_published(out, req, code, msg);
            return false;
        }

        // Update grab state and `last_writer` only after the write succeeded, publishing
        // `last_writer` before replying and emitting `EVENT writer` after the reply.
        let mut writer_ev = None;
        if non_wheel_press && tracking && !bytes.is_empty() {
            let btn = spec.button.expect("checked");
            // Per-button: pressing `btn` clears only `btn` from `cut_released`, preserving any
            // other buttons still awaiting their stale real release.
            if let Some(pos) = self.cut_released.iter().position(|cr| cr.conn == conn) {
                self.cut_released[pos].buttons.retain(|&b| b != btn);
                if self.cut_released[pos].buttons.is_empty() {
                    self.cut_released.remove(pos);
                }
            }
            match &mut self.mouse_grab {
                Some(g) if g.conn == conn => {
                    if !g.held_buttons.contains(&btn) {
                        g.held_buttons.push(btn);
                    }
                    g.last_pos = (spec.col, spec.row);
                }
                _ => {
                    self.mouse_grab = Some(MouseGrab { conn, held_buttons: vec![btn], last_pos: (spec.col, spec.row) });
                }
            }
            writer_ev = self.record_writer(i);
        } else if let Some(g) = self.mouse_grab.as_mut()
            && g.conn == conn
        {
            match spec.action {
                Action::Motion if !bytes.is_empty() => {
                    g.last_pos = (spec.col, spec.row);
                }
                Action::Release => {
                    if let Some(btn) = spec.button {
                        g.held_buttons.retain(|&b| b != btn);
                        if g.held_buttons.is_empty() {
                            self.mouse_grab = None;
                        }
                    }
                }
                _ => {}
            }
        }
        self.reply_ok_published(out, req, &WrittenReply { written: bytes.len() as u64 });
        if let Some(w) = writer_ev {
            self.emit_writer_changed(w);
        }
        true
    }

    /// Encodes synthesized releases for every button in `grab` at its `last_pos`.
    fn encode_grab_releases(&mut self, grab: &MouseGrab, geom: mouse::Geometry, sub_idx: Option<usize>) -> Vec<u8> {
        if !self.term.is_mouse_tracking().unwrap_or(false) {
            return Vec::new();
        }
        let buttons = grab.held_buttons.clone();
        let (col, row) = grab.last_pos;
        let mut fallback = None;
        let enc = match sub_idx.and_then(|j| self.subs[j].mouse.as_mut()) {
            Some(m) => m,
            None => match Mouse::new() {
                Ok(m) => fallback.insert(m),
                Err(_) => return Vec::new(),
            },
        };
        let mut out = Vec::new();
        for btn in buttons {
            if let Ok(b) = enc.encode_release(&self.term, geom, btn, col, row) {
                out.extend_from_slice(&b);
            }
        }
        out
    }

    /// Encodes synthesized releases for every button in the active `mouse_grab` at its `last_pos`.
    fn encode_active_grab_releases(&mut self, geom: mouse::Geometry, sub_idx: Option<usize>) -> Vec<u8> {
        let Some(grab) = self.mouse_grab.take() else { return Vec::new() };
        let out = self.encode_grab_releases(&grab, geom, sub_idx);
        self.mouse_grab = Some(grab);
        out
    }

    /// Ends `conn`'s active `mouse_grab` when its subscription leaves (`unsubscribe` or `Detach`),
    /// synthesizing button release(s) at `last_pos` (unless an upgrade cut already happened).
    fn release_mouse_grab_for(&mut self, conn: ConnId, sub_idx: usize) {
        self.cut_released.retain(|cr| cr.conn != conn);
        if !self.mouse_grab.as_ref().is_some_and(|g| g.conn == conn) {
            return;
        }
        if !self.cut {
            let (cols, rows, cell_w, cell_h) = self.fx.size.get();
            let synth = self.encode_active_grab_releases(mouse::Geometry { cols, rows, cell_w, cell_h }, Some(sub_idx));
            self.mouse_grab = None;
            self.push_grab_bytes(conn, &synth);
        } else {
            self.mouse_grab = None;
        }
    }

    /// Ends any active `mouse_grab` at an upgrade cut so the handoff blob carries clean releases
    /// and the program isn't left with a phantom held button after connections close on commit.
    /// Remembers the released buttons so if the upgrade fails (`TermOp::Resume`), the former
    /// grabber's stale held-button moves and releases are dropped until it presses each button
    /// again or releases it.
    fn release_mouse_grab_on_cut(&mut self) {
        self.release_mouse_grab_and_remember();
    }

    /// Synthesizes release(s) for the active `mouse_grab` in the current encoding, ends the grab,
    /// and records the released buttons in `cut_released` per connection/button.
    fn release_mouse_grab_and_remember(&mut self) {
        let Some(grab) = self.mouse_grab.take() else { return };
        let conn = grab.conn;
        let sub_idx = self.sub_index(conn);
        let (cols, rows, cell_w, cell_h) = self.fx.size.get();
        let tracking = self.term.is_mouse_tracking().unwrap_or(false);
        let synth = self.encode_grab_releases(&grab, mouse::Geometry { cols, rows, cell_w, cell_h }, sub_idx);
        self.push_grab_bytes(conn, &synth);
        if tracking && !grab.held_buttons.is_empty() {
            if let Some(cr) = self.cut_released.iter_mut().find(|cr| cr.conn == conn) {
                for b in grab.held_buttons {
                    if !cr.buttons.contains(&b) {
                        cr.buttons.push(b);
                    }
                }
            } else {
                self.cut_released.push(CutReleased { conn, buttons: grab.held_buttons });
            }
        }
    }

    /// Queues synthesized `mouse_grab` release bytes into the terminal input stream (behind an
    /// open streaming paste if one is active) without touching `last_writer`. Accepted even past
    /// `input_max`: overshoot is bounded to one release per held button (a few bytes).
    fn push_grab_bytes(&mut self, conn: ConnId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.tref.stats.in_bytes.fetch_add(bytes.len() as u64, SeqCst);
        match self.pasting.as_mut() {
            Some(p) => {
                p.push_held_bytes(conn, bytes);
                self.publish_input();
            }
            None => {
                self.input.extend_from_slice(bytes);
                self.flush_input();
            }
        }
    }

    /// The subscription `conn` writes through (`attach` or `own`), for an op named `what`.
    fn writer(&self, conn: ConnId, what: &str) -> Result<usize, (&'static str, String)> {
        let Some(i) = self.sub_index(conn) else {
            return Err((
                code::NOT_SUBSCRIBED,
                format!("{what} for handle {} without a subscription", self.tref.handle),
            ));
        };
        if self.subs[i].role == Role::Watch {
            return Err((code::READ_ONLY, format!("{what} on a watch subscription to {}", self.tref.id)));
        }
        Ok(i)
    }

    /// Queues input for the program from subscription `i`, as typed: `INPUT`'s bytes, an encoded
    /// `key` or `mouse`, a framed `paste`. Typing snaps the writer's view back to live.
    fn write_input(&mut self, i: usize, bytes: &[u8]) -> Result<(), (&'static str, String)> {
        self.write_input_inner(i, bytes, false)
    }

    /// Like [`write_input`], optionally bypassing `input_max` (used solely for button releases of
    /// buttons currently held in `mouse_grab`, bounding overshoot to one release per held button).
    fn write_input_inner(
        &mut self,
        i: usize,
        bytes: &[u8],
        allow_over_max: bool,
    ) -> Result<(), (&'static str, String)> {
        if self.cut {
            // At most once: input the handoff didn't carry is dropped, and said so.
            return Err((
                code::BUSY,
                format!("termd is upgrading; {} B of input to {} dropped", bytes.len(), self.tref.id),
            ));
        }
        if self.subs[i].view.take().is_some() {
            self.push_live_repaint(i, 0);
        }
        let conn = self.subs[i].conn;
        let held = self.pasting.as_ref().map_or(0, |p| p.held_bytes);
        if !allow_over_max && self.input.len() + held + bytes.len() > self.reg.cfg.input_max {
            let msg = format!(
                "{} has {} B of unread input; {} B refused",
                self.tref.id,
                self.input.len() + held,
                bytes.len()
            );
            self.reg.errors.record(code::INPUT_FULL, Some(&self.tref.id), msg.clone());
            return Err((code::INPUT_FULL, msg));
        }
        // Counted once it is taken: input refused above never reaches the program, and is no
        // part of the terminal's input rate (the status document's `in_bps`).
        self.tref.stats.in_bytes.fetch_add(bytes.len() as u64, SeqCst);
        match self.pasting.as_mut() {
            // A paste is streaming: this follows it.
            Some(p) => {
                p.push_held_bytes(conn, bytes);
                self.publish_input();
            }
            None => {
                self.input.extend_from_slice(bytes);
                self.flush_input();
            }
        }
        Ok(())
    }

    /// The screen row a subscription's view starts at, if it is scrolled back.
    fn view_top(&self, i: usize) -> Option<u32> {
        let v = self.subs[i].view.as_ref()?;
        let rows = u32::from(self.cols_rows().1);
        let total = self.term.total_rows().ok()? as u32;
        let top = v
            .anchor
            .snapshot(&self.term)
            .ok()
            .flatten()
            .and_then(|g| self.term.point_from_grid_ref(&g, Space::Screen).ok().flatten())
            .map(|c| c.y)
            .unwrap_or(0);
        Some(top.min(total.saturating_sub(rows)))
    }

    fn push_view_repaint(&mut self, i: usize, top: u32) {
        if self.subs[i].mode == Mode::Cells {
            self.push_view_cells(i, top);
            return;
        }
        if self.subs[i].lag.is_some() || self.subs[i].is_suspended() {
            return; // its resync or unsuspend repaints it
        }
        let vt = repaint::view(&self.term, top);
        let (cols, rows) = self.cols_rows();
        let head = RepaintHead { seq: self.seq, cols, rows, flags: REPAINT_FLAG_VIEW };
        self.send(i, false, frame::encode_repaint(self.tref.handle, head, &vt), None, Some(self.seq));
    }

    fn view(&mut self, conn: ConnId, out: &Arc<ConnOut>, req: u64, delta: Option<i64>, live: bool) -> bool {
        let Some(i) = self.sub_index(conn) else {
            self.reply_err_published(
                out,
                req,
                code::NOT_SUBSCRIBED,
                format!("not subscribed to handle {}", self.tref.handle),
            );
            return false;
        };
        if !matches!(self.subs[i].mode, Mode::Raw | Mode::Cells) {
            self.reply_err_published(out, req, code::UNSUPPORTED, "view needs mode \"raw\" or \"cells\"");
            return false;
        }
        if self.modes.alt {
            self.reply_err_published(
                out,
                req,
                code::ALT_SCREEN,
                "the alternate screen has no scrollback; send the wheel to the program",
            );
            return false;
        }
        let rows = u32::from(self.cols_rows().1);
        let total = self.term.total_rows().unwrap_or(0) as u32;
        let max = total.saturating_sub(rows);
        let cur = self.view_top(i).map_or(0, |top| max - top.min(max));
        let want = if live { 0 } else { (i64::from(cur) + delta.unwrap_or(0)).clamp(0, i64::from(max)) as u32 };
        enum Repaint {
            None,
            Live,
            View(u32),
        }
        let repaint = if want == cur && (want != 0 || self.subs[i].view.is_none()) {
            Repaint::None
        } else if want == 0 {
            self.subs[i].view = None;
            Repaint::Live
        } else {
            let top = max - want;
            match self.term.track_grid_ref(Point::Screen(Coordinate { x: 0, y: top })) {
                Ok(anchor) => {
                    self.subs[i].view = Some(ViewState { anchor });
                    Repaint::View(top)
                }
                Err(e) => {
                    crate::log(&format!("terminal {}: view anchor at row {top}: {e}", self.tref.id));
                    Repaint::None
                }
            }
        };
        self.reply_ok_published(out, req, &ViewReply { offset: u64::from(want), max: u64::from(max) });
        match repaint {
            Repaint::None => {}
            Repaint::Live => self.push_live_repaint(i, 0),
            Repaint::View(top) => self.push_view_repaint(i, top),
        }
        true
    }

    fn compress_step(&mut self) {
        for _ in 0..16 {
            match self.term.compress(CompressionMode::Incremental) {
                Ok(CompressionResult::Pending) => {}
                _ => {
                    self.compress_pending = false;
                    return;
                }
            }
        }
    }

    /// Asks the holder to signal the terminal's process tree (it escalates to `SIGTERM` and
    /// `SIGKILL` by the close rule). Keeps our copy of the PTY master open so `run` keeps draining
    /// shutdown output event-driven and the kernel does not inject an extra `SIGHUP` on master
    /// close; `finish` closes the master once the holder reports `exited`.
    fn kill(&mut self, signal: Signal) {
        self.killing = Some(Instant::now());
        self.reg.hold.send(&json!({"m": "kill", "handle": self.tref.handle, "signal": signal.as_raw()}), &[]);
    }

    /// The terminal is over: tell every subscriber, leave the registry, release it to the
    /// holder, end the thread.
    fn finish(&mut self, exit: Option<Exit>) {
        self.master = None;
        let code = exit.and_then(|e| e.code);
        let signal = exit.and_then(|e| e.signal).map(spawn::signal_name);
        let at_ms = exit.and_then(|e| e.at_ms).unwrap_or_else(ms_since_epoch);
        let exit_status = (code.is_some() || signal.is_some()).then(|| ExitStatus { code, signal: signal.clone() });
        // Record in the close ring BEFORE removing from the registry and BEFORE refusing queued
        // commands so there is zero race window where `subscribe` misses `WireError.ended`.
        // When `exit` is `None` (kill-grace backstop or panic), insert only if absent so we never
        // overwrite an authoritative holder reap already recorded by `route_hold_told`.
        let ended_info = EndedInfo { at_ms, exit: exit_status };
        if exit.is_some() {
            self.reg.record_ended(self.tref.id.clone(), self.created_at, ended_info);
        } else {
            self.reg.record_ended_if_absent(self.tref.id.clone(), self.created_at, ended_info);
        }
        let mut how = match (code, &signal) {
            (Some(c), _) => format!("code {c}"),
            (None, Some(s)) => format!("signal {s}"),
            (None, None) => "unknown status".to_owned(),
        };
        how.push_str(&format!(" at seq {}", self.seq));
        crate::log(&format!("terminal {} ended: {how}", self.tref.id));
        for i in 0..self.subs.len() {
            if let Some(from) = self.subs[i].lag.take() {
                let dropped = self.lag_dropped(i, from);
                self.event_to(i, true, &Event::Lagged { dropped, seq: self.seq });
            }
        }
        self.mouse_grab = None;
        if self.last_writer.take().is_some() {
            self.tref.stats.slow.lock().unwrap().last_writer = None;
            self.legacy_event_all(false, &Event::Writer { writer: None });
        }
        if let Some(p) = self.pasting.take() {
            if let Some(w) = p.waiting {
                Self::reply_terminal_ended(
                    &w.out,
                    w.req,
                    Err(WireError::new(code::NO_TERMINAL, format!("terminal {} ended during the paste", self.tref.id))),
                );
                for s in w.syncs {
                    Self::reply_terminal_ended(
                        &s.out,
                        s.req,
                        Err(WireError::new(code::NO_TERMINAL, format!("terminal {} ended", self.tref.id))),
                    );
                }
                if let Some(d) = w.done {
                    let _ = d.send(false);
                }
            }
            for item in p.held {
                if let HeldItem::Sync(s) = item {
                    Self::reply_terminal_ended(
                        &s.out,
                        s.req,
                        Err(WireError::new(code::NO_TERMINAL, format!("terminal {} ended", self.tref.id))),
                    );
                }
            }
        }
        self.reg.feed.exited(&self.tref, code, signal.clone(), self.seq);
        self.state_ver += 1;
        self.emit_state_all(true, Some(StateReason::Exit));
        self.lease = None;
        self.last_lease = None;
        for i in 0..self.subs.len() {
            let ver = self.subs[i].state_events.then_some(self.state_ver);
            self.event_to(i, true, &Event::Exit { code, signal: signal.clone(), seq: self.seq, ver });
            self.event_to(i, true, &Event::Closed { ver });
        }
        self.subs.clear();
        self.maybe_drop_cells_tracker();
        // The holder lets go first: a `create` that reuses the id can come the moment the terminal
        // leaves the registry, and its spawn, behind this on the link, must find the id free (it
        // was refused `spawn_failed`, "exists", when the release came after).
        self.reg.hold.send(&json!({"m": "release", "handle": self.tref.handle}), &[]);
        // It leaves the registry and the followed set as one step: a follower that hears `closed`
        // and lists finds it gone, and a `create` reusing its id is announced after its `closed`.
        self.reg.feed.closed(&self.tref, || self.reg.remove(&self.tref));
        for (out, req) in self.kill_replies.drain(..) {
            Self::reply_terminal_ended(&out, req, Ok(()));
        }
        for d in self.pending_done.drain(..) {
            let _ = d.send(true);
        }
        self.done = true;
        // Commands that raced the end get a no_terminal answer.
        while let Ok(cmd) = self.rx.try_recv() {
            self.refuse(cmd);
        }
    }

    fn refuse(&self, cmd: Cmd) {
        if let TermOp::Exited(e) = cmd.op {
            // (L5) The holder's reap is authoritative: if `exited` arrived in `self.rx` while
            // `finish(None)` was running (kill-grace backstop or panic), overwrite our placeholder
            // `exit: None` close-ring entry with the holder's report.
            let code = e.code;
            let signal = e.signal.map(spawn::signal_name);
            let at_ms = e.at_ms.unwrap_or_else(ms_since_epoch);
            let exit = (code.is_some() || signal.is_some()).then_some(ExitStatus { code, signal });
            self.reg.record_ended(self.tref.id.clone(), self.created_at, EndedInfo { at_ms, exit });
            return;
        }
        if !matches!(
            cmd.op,
            TermOp::Detach
                | TermOp::Input(_)
                | TermOp::Exited(_)
                | TermOp::Saved { .. }
                | TermOp::Resume
                | TermOp::Cut { .. }
                | TermOp::SuspendConn { .. }
                | TermOp::SetPaceConn { .. }
        ) && !matches!(cmd.op, TermOp::Kill { reply: false, .. })
        {
            let msg = format!("terminal {} is gone", self.tref.id);
            let err = match &cmd.op {
                TermOp::Subscribe { sub, .. } => match self.reg.lookup_ended(&self.tref.id, sub.last_created_at) {
                    Some(ended) => WireError::no_terminal_ended(msg, ended),
                    None => WireError::new(code::NO_TERMINAL, msg),
                },
                _ => WireError::new(code::NO_TERMINAL, msg),
            };
            Self::reply_terminal_ended(&cmd.out, cmd.req, Err(err));
        }
        if let Some(d) = cmd.done {
            let _ = d.send(matches!(cmd.op, TermOp::Kill { .. }));
        }
    }

    /// After a panic: ask the holder to run the close rule, wait for it to reap the program, tell
    /// subscribers, leave the registry. The libghostty terminal is not touched again; `finish`
    /// drops our copy of the master once the program has exited (and the holder keeps its own dup
    /// until reap).
    fn abandon(&mut self) {
        self.reg.hold.send(&json!({"m": "kill", "handle": self.tref.handle, "signal": libc::SIGHUP}), &[]);
        #[cfg(feature = "test-hooks")]
        let skip_wait = crate::test_hooks_armed()
            && std::env::var_os("G3D_TERMD_TEST_ABANDON_NO_WAIT_FILE")
                .is_some_and(|p| std::path::Path::new(&p).exists());
        #[cfg(not(feature = "test-hooks"))]
        let skip_wait = false;
        if !skip_wait {
            let until = Instant::now() + self.reg.cfg.kill_grace + Duration::from_secs(3);
            let mut master_eof = self.eof;
            let mut drain_buf = [0u8; 8192];
            while self.exit.is_none() {
                while let Ok(cmd) = self.rx.try_recv() {
                    match cmd {
                        Cmd { op: TermOp::Exited(e), .. } => {
                            self.exit = Some(e);
                            break;
                        }
                        other => self.refuse(other),
                    }
                }
                if self.exit.is_some() {
                    break;
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let ts = Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
                let (wake_ready, pty_flags) = {
                    let wake = PollFd::new(self.wake.fd(), PollFlags::IN);
                    let mut fds = match self.master.as_ref().filter(|_| !master_eof) {
                        Some(m) => vec![wake, PollFd::new(m, PollFlags::IN)],
                        None => vec![wake],
                    };
                    match poll(&mut fds, Some(&ts)) {
                        Ok(_) => {}
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(_) => break,
                    }
                    (fds[0].revents().contains(PollFlags::IN), fds.get(1).map_or(PollFlags::empty(), |f| f.revents()))
                };
                if wake_ready {
                    self.wake.drain();
                }
                if pty_flags.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                    && let Some(m) = self.master.as_ref()
                {
                    // Drain and discard while waiting for `Exited` so a flooding program never
                    // blocks in `write(2)` until `SIGKILL` after an owner-thread panic.
                    for _ in 0..8 {
                        match rustix::io::read(m, &mut drain_buf) {
                            Ok(0) => {
                                master_eof = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(rustix::io::Errno::AGAIN) => break,
                            Err(rustix::io::Errno::INTR) => continue,
                            Err(_) => {
                                master_eof = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        let message = format!("termd's owner thread for {} failed; the terminal is closed", self.tref.id);
        self.event_all(true, &Event::Error { code: code::PANIC.into(), message });
        let exit = self.exit;
        self.finish(exit);
    }
}

/// Sends `Detach` for a closed connection without waiting.
pub fn detach(t: &TermRef, conn: ConnId) {
    let _ = t.send(Cmd { conn, out: ConnOut::new(), req: 0, op: TermOp::Detach, done: None });
}

/// The `stop` op and a clean shutdown: kill every terminal and wait for each to end.
pub async fn kill_all(reg: &Registry) {
    let mut waits = Vec::new();
    for t in reg.all() {
        let (tx, rx) = oneshot::channel();
        let cmd = Cmd {
            conn: 0,
            out: ConnOut::new(),
            req: 0,
            op: TermOp::Kill { signal: Signal::HUP, reply: false },
            done: Some(tx),
        };
        if t.send(cmd).is_ok() {
            waits.push(rx);
        }
    }
    for w in waits {
        let _ = w.await;
    }
}

/// True when `bytes` is empty or consists solely of DEC focus-in (`ESC [ I`) / focus-out
/// (`ESC [ O`) reports, which do not count as interactive typing for `last_writer`.
fn is_focus_only(mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        if let Some(rest) = bytes.strip_prefix(b"\x1b[I").or_else(|| bytes.strip_prefix(b"\x1b[O")) {
            bytes = rest;
        } else {
            return false;
        }
    }
    true
}

/// A byte count for people: `512 B`, `4 MiB`.
fn status_size(n: u64) -> String {
    match n {
        n if n >= 1 << 20 && n % (1 << 20) == 0 => format!("{} MiB", n >> 20),
        n if n >= 1 << 10 && n % (1 << 10) == 0 => format!("{} KiB", n >> 10),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    /// Every reply emitted by `owner.rs` must go through a `*_published` method on `Owner` (so
    /// `stats.slow.subs` and `stats.slow.flow` are published ahead of the reply frame) or the
    /// single end-of-life helper `reply_terminal_ended` (used only in `finish` / `refuse`).
    #[test]
    fn owner_replies_only_in_published_or_end_of_life_helpers() {
        const ALLOWED: &[&str] = &[
            "reply_ok_published",
            "reply_err_published",
            "reply_owned_published",
            "reply_checked_published",
            "reply_frame_published",
            "reply_syncs_published",
            "reply_syncs_err_published",
            "reply_terminal_ended",
        ];
        let src = include_str!("owner.rs");
        let prod = src.split("#[cfg(test)]\nmod tests").next().expect("test module marker");
        let mut current_fn: Option<String> = None;
        let mut fn_depth: Option<i32> = None;
        let mut depth: i32 = 0;
        let mut out_reply_hits = 0usize;
        let mut ty_reply_hits = 0usize;
        let mut terminal_ended_calls = 0usize;

        for (idx, line) in prod.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let code = trimmed.split("//").next().unwrap_or("");
            if depth <= 1
                && let Some(rest) = code
                    .strip_prefix("fn ")
                    .or_else(|| code.strip_prefix("pub fn "))
                    .or_else(|| code.strip_prefix("pub(crate) fn "))
                    .or_else(|| code.strip_prefix("async fn "))
                    .or_else(|| code.strip_prefix("pub async fn "))
            {
                let name = rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or("");
                if !name.is_empty() {
                    current_fn = Some(name.to_owned());
                    fn_depth = Some(depth);
                }
            }
            let who = current_fn.as_deref().unwrap_or("<top-level>");
            let has_out = code.contains("out::reply_");
            let has_ty = code.contains("ty::REPLY");
            let has_raw_ident = code
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|tok| matches!(tok, "reply_ok" | "reply_err"));
            if has_out || has_ty || has_raw_ident {
                assert!(
                    ALLOWED.contains(&who),
                    "owner.rs:{} calls or imports raw reply outside allowed helpers (in fn `{who}`): {trimmed}",
                    idx + 1
                );
                out_reply_hits += usize::from(has_out);
                ty_reply_hits += usize::from(has_ty);
            }
            if code.contains("reply_terminal_ended(") {
                assert!(
                    matches!(who, "finish" | "refuse" | "reply_terminal_ended"),
                    "owner.rs:{} calls reply_terminal_ended outside finish/refuse (in fn `{who}`): {trimmed}",
                    idx + 1
                );
                if who != "reply_terminal_ended" {
                    terminal_ended_calls += 1;
                }
            }
            let mut in_str = false;
            let mut in_char = false;
            let mut esc = false;
            let bytes = code.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                if esc {
                    esc = false;
                } else if in_str {
                    if b == b'\\' {
                        esc = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else if in_char {
                    if b == b'\\' {
                        esc = true;
                    } else if b == b'\'' {
                        in_char = false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'\''
                            if bytes.get(i + 2) == Some(&b'\'')
                                || (bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'')) =>
                        {
                            in_char = true;
                        }
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if fn_depth == Some(depth) {
                                current_fn = None;
                                fn_depth = None;
                            }
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
        }
        assert!(out_reply_hits >= 5, "expected out::reply_ calls in allowed helpers, found {out_reply_hits}");
        assert!(ty_reply_hits >= 2, "expected ty::REPLY uses in allowed helpers, found {ty_reply_hits}");
        assert!(
            terminal_ended_calls >= 5,
            "expected reply_terminal_ended calls in finish/refuse, found {terminal_ended_calls}"
        );
    }

    #[test]
    fn cells_payload_fits_respects_max_frame_boundary() {
        let max_body = g3d_wire::frame::DEFAULT_MAX_FRAME - g3d_wire::CELLS_PREFIX_LEN;
        assert!(super::Owner::cells_payload_fits(0));
        assert!(super::Owner::cells_payload_fits(max_body));
        assert!(!super::Owner::cells_payload_fits(max_body + 1));
        assert!(!super::Owner::cells_payload_fits(usize::MAX));
    }

    /// Standard RFC 4648 base64 encoder for unit tests (zero external deps).
    fn b64(input: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 0x3f) as usize] as char);
            out.push(T[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 { T[((n >> 6) & 0x3f) as usize] as char } else { '=' });
            out.push(if chunk.len() > 2 { T[(n & 0x3f) as usize] as char } else { '=' });
        }
        out
    }

    #[test]
    fn osc52_clipboard_callback_decodes_clears_blocks_queries_and_enforces_limits() {
        use super::*;

        let fx = Rc::new(Fx::default());
        let meta = Meta {
            argv: vec!["/bin/sh".into()],
            login: false,
            cwd: "/".into(),
            env: Vec::new(),
            scrollback: 1024,
            colors: Colors::default(),
            cell_px: [8, 16],
            term: "xterm-256color".into(),
            created_at: 1,
            label: String::new(),
        };
        let mut term = Terminal::new(80, 24).unwrap();
        configure(&mut term, &fx, &meta, 80, 24, true).unwrap();

        let drain = |fx: &Fx| -> Vec<(String, String)> {
            fx.clipboard_bytes.set(0);
            fx.clipboard.borrow_mut().drain(..).collect()
        };

        // No Cells subscribers listening -> valid write produces zero queued allocations, and
        // Kitty OSC 5522 writes receive ENOSYS (rather than a false DONE).
        fx.emit_clipboard.set(false);
        term.vt_write(b"\x1b]52;c;aGVsbG8=\x07");
        assert!(drain(&fx).is_empty());
        assert!(fx.replies.borrow().is_empty());
        term.vt_write(
            b"\x1b]5522;type=write:id=t1;\x1b\\\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGk=\x1b\\\x1b]5522;type=wdata;\x1b\\",
        );
        assert!(drain(&fx).is_empty());
        let headless_reply = String::from_utf8_lossy(&std::mem::take(&mut *fx.replies.borrow_mut())).into_owned();
        assert!(headless_reply.contains("ENOSYS"), "headless OSC 5522 write must reply ENOSYS, got {headless_reply:?}");

        // Enable Cells delivery: standard, primary, selection, default empty target, and clear.
        fx.emit_clipboard.set(true);
        term.vt_write(b"\x1b]52;c;aGVsbG8=\x07");
        term.vt_write(b"\x1b]52;p;cHJpbWFyeQ==\x1b\\");
        term.vt_write(b"\x1b]52;s;c2Vs\x07");
        term.vt_write(b"\x1b]52;;ZGVmYXVsdA==\x07");
        term.vt_write(b"\x1b]52;c;\x07");
        assert_eq!(
            drain(&fx),
            vec![
                ("c".into(), "hello".into()),
                ("p".into(), "primary".into()),
                ("s".into(), "sel".into()),
                ("c".into(), "default".into()),
                ("c".into(), String::new()),
            ]
        );

        // OSC 52 `?` queries produce neither a PTY reply nor a clipboard event.
        term.vt_write(b"\x1b]52;c;?\x07\x1b]52;p;?\x1b\\\x1b]52;;?\x07");
        assert!(drain(&fx).is_empty());
        assert!(fx.replies.borrow().is_empty(), "OSC 52 query must never elicit a PTY reply");

        // Invalid base64 and invalid UTF-8 (`0xff` -> `/w==`) are safely ignored.
        term.vt_write(b"\x1b]52;c;***not-base64***\x07\x1b]52;c;/w==\x07");
        assert!(drain(&fx).is_empty());

        // Exact `MAX_CLIPBOARD_BYTES` (1 MiB) passes; 1 MiB + 1 byte is safely dropped.
        let exact = vec![b'x'; MAX_CLIPBOARD_BYTES];
        let seq_ok = format!("\x1b]52;c;{}\x07", b64(&exact));
        term.vt_write(seq_ok.as_bytes());
        let got = drain(&fx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "c");
        assert_eq!(got[0].1.len(), MAX_CLIPBOARD_BYTES);

        let over = vec![b'y'; MAX_CLIPBOARD_BYTES + 1];
        let seq_over = format!("\x1b]52;c;{}\x07", b64(&over));
        term.vt_write(seq_over.as_bytes());
        assert!(drain(&fx).is_empty(), "payload > MAX_CLIPBOARD_BYTES must be dropped");

        // Burst cap: > MAX_CLIPBOARD_EVENTS_PER_READ writes in one chunk stay bounded.
        let mut burst = Vec::new();
        for i in 0..(MAX_CLIPBOARD_EVENTS_PER_READ + 8) {
            let payload = b64(format!("msg-{i}").as_bytes());
            burst.extend_from_slice(format!("\x1b]52;c;{payload}\x07").as_bytes());
        }
        term.vt_write(&burst);
        let kept = drain(&fx);
        assert_eq!(kept.len(), MAX_CLIPBOARD_EVENTS_PER_READ);
        assert_eq!(kept.first().unwrap().1, "msg-8");
        assert_eq!(kept.last().unwrap().1, format!("msg-{}", MAX_CLIPBOARD_EVENTS_PER_READ + 7));
    }

    #[test]
    fn pace_hz_validation_enforces_range_and_directs_zero_to_suspend() {
        use super::{MAX_PACE_HZ, MIN_PACE_HZ, validate_pace_hz};

        let err0 = validate_pace_hz(0).unwrap_err();
        assert!(err0.contains("suspend"), "0 Hz error must direct caller to suspend: {err0}");
        assert_eq!(validate_pace_hz(MIN_PACE_HZ), Ok(1));
        assert_eq!(validate_pace_hz(60), Ok(60));
        assert_eq!(validate_pace_hz(MAX_PACE_HZ), Ok(1000));
        assert!(validate_pace_hz(MAX_PACE_HZ + 1).is_err());
        assert!(validate_pace_hz(u16::MAX).is_err());
    }

    #[test]
    fn pace_bucket_leading_edge_burst_refill_cap_floor_and_set_hz() {
        use super::{CELLS_BURST, MAX_PACE_HZ, MIN_PACE_HZ, PaceBucket};
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut b = PaceBucket::new(60, t0);
        assert_eq!(b.tokens_at(t0), CELLS_BURST);
        assert!(b.is_ready(t0));
        assert_eq!(b.due_in(t0), None);

        // 3 rapid frames consume 3.0 -> 2.0 -> 1.0 -> 0.0 at dt = 0 with zero wait.
        for expected_after in [2.0, 1.0, 0.0] {
            assert!(b.is_ready(t0));
            assert_eq!(b.due_in(t0), None);
            b.consume_one(t0);
            assert!((b.tokens_at(t0) - expected_after).abs() < 1e-12);
        }
        assert!(!b.is_ready(t0));

        // At 60 Hz, due_in is ~16.6667 ms and advancing by exactly due_in makes it ready.
        let wait60 = b.due_in(t0).expect("must wait when tokens == 0");
        assert!(wait60 >= Duration::from_nanos(16_666_666) && wait60 <= Duration::from_nanos(16_666_668));
        assert!(!b.is_ready(t0 + Duration::from_millis(8)));
        assert!(b.is_ready(t0 + wait60));

        // Forced FULL when tokens is fractional (0.3) deducts 1.0 floored at 0.0 (never negative!).
        let t_frac = t0 + Duration::from_millis(5); // 0.3 tokens at 60 Hz
        assert!((b.tokens_at(t_frac) - 0.3).abs() < 1e-9);
        b.consume_one(t_frac);
        assert_eq!(b.tokens_at(t_frac), 0.0);

        // Long idle caps strictly at CELLS_BURST (3.0), never accumulating unbounded tokens.
        let t_idle = t_frac + Duration::from_secs(3600);
        assert_eq!(b.tokens_at(t_idle), CELLS_BURST);
        assert_eq!(b.due_in(t_idle), None);

        // set_hz refills at the OLD rate first before applying the new rate:
        // start at 0.0 tokens @ 1 Hz, wait 200 ms -> 0.2 tokens; switching to 100 Hz must keep
        // 0.2 tokens (not retroactively mint 20 tokens!), then +8 ms reaches 1.0!
        let mut b2 = PaceBucket::new(1, t0);
        b2.consume_one(t0);
        b2.consume_one(t0);
        b2.consume_one(t0);
        let t_200ms = t0 + Duration::from_millis(200);
        b2.set_hz(100, t_200ms);
        assert!((b2.tokens_at(t_200ms) - 0.2).abs() < 1e-9, "got {}", b2.tokens_at(t_200ms));
        assert!(!b2.is_ready(t_200ms));
        let due_after_raise = b2.due_in(t_200ms).unwrap();
        assert!(due_after_raise >= Duration::from_millis(8) && due_after_raise <= Duration::from_micros(8001));
        assert!(b2.is_ready(t_200ms + due_after_raise));

        // Reverse direction: start at 0.0 tokens @ 100 Hz, wait 5 ms -> 0.5 tokens; lowering to
        // 1 Hz must preserve those earned 0.5 tokens (needing 500 ms more, not 1000 ms).
        let mut b3 = PaceBucket::new(100, t0);
        b3.consume_one(t0);
        b3.consume_one(t0);
        b3.consume_one(t0);
        let t_5ms = t0 + Duration::from_millis(5);
        b3.set_hz(1, t_5ms);
        assert!((b3.tokens_at(t_5ms) - 0.5).abs() < 1e-9);
        assert_eq!(b3.due_in(t_5ms), Some(Duration::from_millis(500)));

        // reset restores full CELLS_BURST immediately.
        b3.reset(t_5ms);
        assert_eq!(b3.tokens_at(t_5ms), CELLS_BURST);
        assert_eq!(b3.due_in(t_5ms), None);

        // Exhaustive check: for EVERY valid hz in 1..=1000, advancing by due_in(now) from 0.0
        // and from fractional tokens always reaches tokens_at >= 1.0 (no IEEE-754 under-shoot).
        for hz in MIN_PACE_HZ..=MAX_PACE_HZ {
            let mut bk = PaceBucket::new(hz, t0);
            bk.consume_one(t0);
            bk.consume_one(t0);
            bk.consume_one(t0);
            let w0 = bk.due_in(t0).unwrap();
            assert!(!w0.is_zero(), "hz={hz}: zero wait while tokens==0");
            assert!(bk.is_ready(t0 + w0), "hz={hz}: tokens_at(t0 + {w0:?}) = {} < 1.0", bk.tokens_at(t0 + w0));
            let half = t0 + w0 / 2;
            if let Some(w1) = bk.due_in(half) {
                assert!(
                    bk.is_ready(half + w1),
                    "hz={hz} half: tokens_at(half + {w1:?}) = {} < 1.0",
                    bk.tokens_at(half + w1)
                );
            }
        }
    }

    #[test]
    fn sliding_window_frame_ack_accumulation_wakeup_edge_and_cap() {
        use super::{CELLS_INFLIGHT_WINDOW, add_frame_ack, apply_inflight_window};
        use std::sync::atomic::{AtomicU32, Ordering::AcqRel};

        let counter = AtomicU32::new(0);
        // 0 -> 1 triggers wake; 1 -> 3 does not.
        assert!(add_frame_ack(&counter, 1));
        assert!(!add_frame_ack(&counter, 2));
        assert_eq!(counter.swap(0, AcqRel), 3);

        // After drain, next ack triggers wake again.
        assert!(add_frame_ack(&counter, 2));
        assert_eq!(counter.swap(0, AcqRel), 2);

        // Window math: starts at 3, saturates down to 0, adds up capped at CELLS_INFLIGHT_WINDOW (3).
        let mut w = CELLS_INFLIGHT_WINDOW;
        assert_eq!(w, 3);
        w = w.saturating_sub(1);
        w = w.saturating_sub(1);
        w = w.saturating_sub(1);
        assert_eq!(w, 0);
        w = w.saturating_sub(1);
        assert_eq!(w, 0);
        w = apply_inflight_window(w, 2);
        assert_eq!(w, 2);
        w = apply_inflight_window(w, 5);
        assert_eq!(w, CELLS_INFLIGHT_WINDOW);

        // Saturating u32 protection: near-MAX counter never wraps to 0 on huge FRAME_ACK flood.
        let flood = AtomicU32::new(u32::MAX - 10);
        assert!(!add_frame_ack(&flood, u16::MAX));
        assert_eq!(flood.swap(0, AcqRel), u32::MAX);
        assert_eq!(apply_inflight_window(0, u32::MAX), CELLS_INFLIGHT_WINDOW);
    }

    #[test]
    fn cells_drop_hold_cleared_by_pty_output_survives_other_sub_flush() {
        use super::*;

        let reg = Registry::for_test(8);
        let (tref, rx) = TermRef::for_test_with_rx("drop-hold-test", 1);
        let wake = Arc::new(Wake::new().expect("wake fd"));
        let fx = Rc::new(Fx::default());
        let meta = Meta {
            argv: vec!["/bin/sh".into()],
            login: false,
            cwd: "/".into(),
            env: Vec::new(),
            scrollback: 1024,
            colors: Colors::default(),
            cell_px: [8, 16],
            term: "xterm-256color".into(),
            created_at: 1,
            label: String::new(),
        };
        let mut term = Terminal::new(80, 24).unwrap();
        configure(&mut term, &fx, &meta, 80, 24, true).unwrap();

        let now = Instant::now();
        let make_cells_sub = |conn: ConnId, window: u16, drop_hold: bool| Sub {
            conn,
            client: format!("c{conn}"),
            out: ConnOut::new(),
            shared: Arc::new(SubShared::new(wake.clone())),
            role: Role::Attach,
            mode: Mode::Cells,
            flow: Flow::Lossy,
            want_flow: None,
            viewport: None,
            view: None,
            sent_end: 0,
            lag: None,
            mouse: None,
            state_events: true,
            handle_suspended: false,
            conn_suspended: false,
            pending_history_rows: 0,
            cells_frame_id: 0,
            cells_baseline: crate::cells::CellsBaseline::default(),
            cells_inflight_window: window,
            cells_frame_acks: Some(Arc::new(AtomicU32::new(0))),
            cells_pace: PaceBucket::new(DEFAULT_PACE_HZ, now),
            cells_drop_hold: drop_hold,
            cells_sync_epoch: 0,
        };

        let mut owner = Owner {
            reg,
            tref,
            wake: wake.clone(),
            rx,
            term,
            keyboard: None,
            fx,
            master: None,
            slot: 0,
            exit: None,
            seq: 0,
            subs: vec![
                // Sub A: previously dropped an oversized frame and is currently window-gated.
                make_cells_sub(1, 0, true),
                // Sub B: open window and ready to flush immediately.
                make_cells_sub(2, CELLS_INFLIGHT_WINDOW, false),
            ],
            input: Vec::new(),
            modes: Modes::default(),
            title: String::new(),
            pwd: String::new(),
            eof: false,
            last_output: now,
            compress_pending: false,
            snap_seq: 0,
            last_snap: now,
            kept_seq: 0,
            unconfirmed: VecDeque::new(),
            cut: false,
            killing: None,
            leaving_kill: false,
            kill_replies: Vec::new(),
            pending_done: Vec::new(),
            done: false,
            flow_shown: "live",
            sampled: None,
            snap_sizes: [0, 0],
            pasting: None,
            paste_over: Vec::new(),
            lease: None,
            last_lease: None,
            last_writer: None,
            mouse_grab: None,
            cut_released: Vec::new(),
            mouse_reset: mouse::MouseResetScanner::new(),
            owner_seq: 1,
            created_at: 1,
            state_ver: 1,
            cells: None,
            cells_dirty: false,
            cells_error_logged: false,
            cells_sync_since: None,
            cells_sync_released: false,
            cells_sync_epoch: 0,
            cells_sync_was_on: false,
        };

        // While held with no new PTY output, Sub A must not report pending (prevents spin).
        assert!(!owner.cells_sub_has_pending(&owner.subs[0]));

        // New PTY output arrives: Owner::process() clears A.cells_drop_hold and marks dirty.
        owner.process(Arc::from(b"new output\r\n".as_slice()));
        assert!(!owner.subs[0].cells_drop_hold, "Owner::process() must clear cells_drop_hold on every sub");
        assert!(owner.cells_dirty);
        assert!(owner.cells_sub_has_pending(&owner.subs[0]));

        // Sub B flushes immediately and clears global `self.cells_dirty` while A stays window-gated.
        owner.flush_cells(false);
        assert!(!owner.cells_dirty, "Sub B flush clears global cells_dirty");
        assert_eq!(owner.subs[1].cells_frame_id, 1, "Sub B must receive its CELLS frame");
        assert_eq!(owner.subs[0].cells_frame_id, 0, "Sub A is still window-gated");

        // Regression check: Sub A must still have pending cells after global cells_dirty cleared.
        assert!(
            owner.cells_sub_has_pending(&owner.subs[0]),
            "Sub A must remain pending after Sub B clears global cells_dirty"
        );

        // Once Sub A receives FRAME_ACK (window opens), flushing delivers its frame.
        owner.subs[0].cells_inflight_window = 1;
        owner.flush_cells(false);
        assert_eq!(owner.subs[0].cells_frame_id, 1, "Sub A must recover once FRAME_ACK opens its window");
        assert!(!owner.cells_sub_has_pending(&owner.subs[0]));
    }
}
