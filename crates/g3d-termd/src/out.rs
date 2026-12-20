//! A connection's outbound queue. Owner threads and the request handler push frames; the
//! connection's writer task drains them to the socket in order. Each subscription's share
//! of the queue is counted, so an owner thread can drop a lagging lossy subscriber's
//! frames or pause its PTY for a blocking owner (PROTOCOL.md, "Flow control").

use g3d_wire::frame::{self, ty};
use g3d_wire::msg::{ReplyErr, ReplyOk, WireError};
use serde::Serialize;
use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::{Notify, watch};

/// A lossy subscriber whose queue would pass this is dropped and, once drained, resynced
/// (`--lossy-queue`).
static LOSSY_MAX: AtomicUsize = AtomicUsize::new(4 << 20);
/// A blocking owner whose queue passes this pauses the PTY (`--block-high`)...
static BLOCK_HIGH: AtomicUsize = AtomicUsize::new(1 << 20);
/// ...until it drains below this (`--block-low`).
static BLOCK_LOW: AtomicUsize = AtomicUsize::new(256 << 10);

/// Sets the flow limits, once, at the brain's start.
pub fn set_limits(lossy: usize, high: usize, low: usize) {
    LOSSY_MAX.store(lossy, SeqCst);
    BLOCK_HIGH.store(high, SeqCst);
    BLOCK_LOW.store(low, SeqCst);
}

pub fn lossy_max() -> usize {
    LOSSY_MAX.load(SeqCst)
}

/// Wakes an owner thread out of `poll`: an eventfd (Linux) or a pipe.
pub struct Wake {
    rd: OwnedFd,
    wr: Option<OwnedFd>,
}

impl Wake {
    pub fn new() -> std::io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use rustix::event::{EventfdFlags, eventfd};
            let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
            Ok(Wake { rd: fd, wr: None })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let (rd, wr) = g3d_hold::pipe(true)?;
            Ok(Wake { rd, wr: Some(wr) })
        }
    }

    pub fn fd(&self) -> &OwnedFd {
        &self.rd
    }

    pub fn wake(&self) {
        let one = 1u64.to_ne_bytes();
        let fd = self.wr.as_ref().unwrap_or(&self.rd);
        let _ = rustix::io::write(fd, if self.wr.is_some() { &one[..1] } else { &one[..] });
    }

    /// Clears pending wakes.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        while matches!(rustix::io::read(&self.rd, &mut buf), Ok(n) if n > 0) {}
    }
}

/// What a subscription shares between its owner thread and its connection's writer.
pub struct SubShared {
    /// Bytes of this subscription's frames queued and not yet written (all kinds, including `Keep`).
    pub queued: AtomicUsize,
    /// Bytes of this subscription's droppable (`Data` or `Event`, non-`Keep`) frames queued and
    /// not yet written. Used by the lossy overflow check so `Keep` frames ahead of a `REPAINT`
    /// (initial/unsuspend/resync `EVENT state`, `EVENT lagged`) never trip lag on an empty data queue.
    pub droppable_queued: AtomicUsize,
    /// A blocking owner over its high mark: the owner thread stops reading the PTY.
    pub paused: AtomicBool,
    /// A lossy subscriber whose frames were dropped: the owner thread queues nothing more
    /// for it but `Keep` frames, and resyncs it once `queued` reaches 0.
    pub lagging: AtomicBool,
    /// Resyncs so far (the status document's `lags`).
    pub lags: AtomicU64,
    /// The owner thread to wake when it may read again or resync; `None` for a queue that is only
    /// counted (a `terminals_follow`er's: no thread waits on it).
    pub wake: Option<Arc<Wake>>,
}

impl SubShared {
    pub fn new(wake: Arc<Wake>) -> Self {
        Self { wake: Some(wake), ..Self::counted() }
    }

    /// A queue that is only counted: nothing pauses on it or resyncs from it.
    pub fn counted() -> Self {
        Self {
            queued: AtomicUsize::new(0),
            droppable_queued: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            lagging: AtomicBool::new(false),
            lags: AtomicU64::new(0),
            wake: None,
        }
    }

    fn wake(&self) {
        if let Some(w) = &self.wake {
            w.wake();
        }
    }

    /// The owner thread pauses reads when over the high mark. Rechecks after setting the
    /// flag so a writer that drained in between can't leave it paused forever.
    pub fn maybe_pause(&self) -> bool {
        if self.queued.load(SeqCst) <= BLOCK_HIGH.load(SeqCst) {
            return false;
        }
        self.paused.store(true, SeqCst);
        if self.queued.load(SeqCst) < BLOCK_LOW.load(SeqCst) {
            self.paused.store(false, SeqCst);
            return false;
        }
        true
    }

    fn written(&self, total: usize, droppable: usize) {
        if droppable > 0 {
            self.droppable_queued.fetch_sub(droppable, SeqCst);
        }
        let left = self.queued.fetch_sub(total, SeqCst) - total;
        if left < BLOCK_LOW.load(SeqCst) && self.paused.swap(false, SeqCst) {
            self.wake();
        }
        if left == 0 && self.lagging.load(SeqCst) {
            self.wake();
        }
    }
}

/// How a subscription's frame fares when the subscriber lags.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `OUTPUT` or `REPAINT`. `prev_end` is the subscriber's stream position before this
    /// frame: if it is dropped, delivery stopped there.
    Data { prev_end: u64 },
    /// An event a resync restates (`title`, `modes`, `pwd`, `size`) or one that loses
    /// nothing by going (`bell`): dropped with the data.
    Event,
    /// Never dropped: `role`, `lagged`, `exit`, `closed`, `error`, and (1.10) initial, resync,
    /// unsuspend, and `exit`-reason `state` frames. None can be produced at a rate the program
    /// controls.
    Keep,
}

pub struct Item {
    head: Vec<u8>,
    body: Option<Arc<[u8]>>,
    sub: Option<Arc<SubShared>>,
    kind: Kind,
}

impl Item {
    fn len(&self) -> usize {
        self.head.len() + self.body.as_ref().map_or(0, |b| b.len())
    }
}

#[derive(Default)]
struct Q {
    items: VecDeque<Item>,
    closed: bool,
    close_after: bool,
}

pub struct ConnOut {
    q: Mutex<Q>,
    notify: Notify,
    /// Signals `true` once the writer has ended: everything it was going to write is in the
    /// socket (and `SHUT_WR` sent), or it failed.
    flushed: watch::Sender<bool>,
    /// Cumulative bytes accepted by the underlying socket (`poll_write` returning `Ok(n)`),
    /// so drain backstops detect forward progress without polling.
    written_bytes: watch::Sender<u64>,
}

impl Default for ConnOut {
    fn default() -> Self {
        Self {
            q: Mutex::new(Q::default()),
            notify: Notify::new(),
            flushed: watch::Sender::new(false),
            written_bytes: watch::Sender::new(0),
        }
    }
}

/// What [`ConnOut::drop_sub_frames`] removed from a subscription's queue.
#[derive(Debug, Clone, Copy, Default)]
pub struct DropResult {
    /// `prev_end` of the first `Kind::Data` frame dropped, or `None` when only events were dropped.
    pub stop: Option<u64>,
    /// Total wire bytes of dropped `Kind::Data` frames (`OUTPUT` / `REPAINT` / `CELLS`), excluding
    /// `Kind::Event` frames.
    pub data_bytes: u64,
}

impl ConnOut {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn push(&self, item: Item) {
        let mut q = self.q.lock().unwrap();
        if q.closed || q.close_after {
            return;
        }
        if let Some(s) = &item.sub {
            let n = item.len();
            s.queued.fetch_add(n, SeqCst);
            if item.kind != Kind::Keep {
                s.droppable_queued.fetch_add(n, SeqCst);
            }
        }
        q.items.push_back(item);
        drop(q);
        self.notify.notify_one();
    }

    /// A connection-level frame (reply, welcome, error, an `INPUT`'s error event).
    pub fn frame(&self, bytes: Vec<u8>) {
        self.push(Item { head: bytes, body: None, sub: None, kind: Kind::Keep });
    }

    /// A frame counted against a subscription's queue.
    pub fn sub_frame(&self, sub: &Arc<SubShared>, kind: Kind, head: Vec<u8>, body: Option<Arc<[u8]>>) {
        self.push(Item { head, body, sub: Some(sub.clone()), kind });
    }

    /// Removes a subscription's queued frames, all but `Keep` ones. Frames the writer has
    /// already taken still go out. Returns where the subscriber's stream stops (the
    /// `prev_end` of the first `Data` frame dropped) and the wire bytes of dropped `Data` frames.
    pub fn drop_sub_frames(&self, sub: &Arc<SubShared>) -> DropResult {
        let mut q = self.q.lock().unwrap();
        let mut res = DropResult::default();
        let mut freed = 0usize;
        q.items.retain(|it| {
            let mine = it.sub.as_ref().is_some_and(|s| Arc::ptr_eq(s, sub)) && it.kind != Kind::Keep;
            if mine {
                let n = it.len();
                freed += n;
                if let Kind::Data { prev_end } = it.kind {
                    res.stop.get_or_insert(prev_end);
                    res.data_bytes = res.data_bytes.saturating_add(n as u64);
                }
            }
            !mine
        });
        drop(q);
        if freed > 0 {
            sub.written(freed, freed);
        }
        res
    }

    /// Stops the queue now: queued frames are discarded and later pushes ignored.
    pub fn close(&self) {
        let mut q = self.q.lock().unwrap();
        q.closed = true;
        let items: Vec<Item> = q.items.drain(..).collect();
        drop(q);
        for it in items {
            if let Some(s) = &it.sub {
                let n = it.len();
                let drop_n = if it.kind != Kind::Keep { n } else { 0 };
                s.written(n, drop_n);
            }
        }
        self.notify.notify_one();
    }

    /// Writes what is queued, then ends the connection (after an `ERROR`, or `stop`).
    pub fn close_after_drain(&self) {
        self.q.lock().unwrap().close_after = true;
        self.notify.notify_one();
    }

    /// Queues one final connection-level frame and marks the queue to close after draining under
    /// one lock, so no concurrent owner event or status push can land behind it.
    pub fn frame_and_close_after_drain(&self, bytes: Vec<u8>) {
        let mut q = self.q.lock().unwrap();
        if !q.closed && !q.close_after {
            q.items.push_back(Item { head: bytes, body: None, sub: None, kind: Kind::Keep });
        }
        q.close_after = true;
        drop(q);
        self.notify.notify_one();
    }

    /// The frames queued and not yet taken by a writer, each whole (for unit tests).
    #[cfg(test)]
    pub fn queued_frames(&self) -> Vec<Vec<u8>> {
        let q = self.q.lock().unwrap();
        q.items.iter().map(|it| [&it.head[..], it.body.as_deref().unwrap_or(&[])].concat()).collect()
    }

    pub fn is_closed(&self) -> bool {
        self.q.lock().unwrap().closed
    }

    /// Whether the writer has ended: after `close_after_drain`, that the last frame queued (an
    /// `ERROR`, a follower's last document) has been handed to the socket, where the peer can
    /// read it even once this process has gone.
    pub fn written_out(&self) -> bool {
        *self.flushed.borrow()
    }

    /// Subscribes to the writer-finished signal (`true` once `run_writer` exits).
    pub fn subscribe_flushed(&self) -> watch::Receiver<bool> {
        self.flushed.subscribe()
    }

    /// Subscribes to the cumulative count of bytes written into the socket.
    pub fn subscribe_progress(&self) -> watch::Receiver<u64> {
        self.written_bytes.subscribe()
    }

    /// Waits until the writer has finished flushing and shut down (or exited on error).
    pub async fn wait_flushed(&self) {
        let mut rx = self.flushed.subscribe();
        let _ = rx.wait_for(|&done| done).await;
    }

    /// Writes the queue to `w` until the connection closes.
    pub async fn run_writer<W: tokio::io::AsyncWrite + Unpin>(&self, w: W) {
        struct FlushGuard<'a>(&'a watch::Sender<bool>);
        impl Drop for FlushGuard<'_> {
            fn drop(&mut self) {
                let _ = self.0.send_replace(true);
            }
        }
        let _guard = FlushGuard(&self.flushed);
        let w = CountingWriter { inner: w, progress: &self.written_bytes, written: 0 };
        self.write_queue(w).await;
    }

    async fn write_queue<W: tokio::io::AsyncWrite + Unpin>(&self, w: W) {
        use tokio::io::AsyncWriteExt;
        let mut w = tokio::io::BufWriter::with_capacity(256 << 10, w);
        loop {
            let batch: Vec<Item> = loop {
                let notified = self.notify.notified();
                let finish;
                {
                    let mut q = self.q.lock().unwrap();
                    if q.closed {
                        return;
                    }
                    if !q.items.is_empty() {
                        let n = q.items.len().min(256);
                        break q.items.drain(..n).collect();
                    }
                    finish = q.close_after;
                    if finish {
                        q.closed = true;
                    }
                }
                if finish {
                    let _ = w.flush().await;
                    let _ = w.shutdown().await;
                    return;
                }
                notified.await;
            };
            let mut ok = true;
            for it in &batch {
                if w.write_all(&it.head).await.is_err() {
                    ok = false;
                    break;
                }
                if let Some(b) = &it.body
                    && w.write_all(b).await.is_err()
                {
                    ok = false;
                    break;
                }
            }
            if ok && w.flush().await.is_err() {
                ok = false;
            }
            for it in &batch {
                if let Some(s) = &it.sub {
                    let n = it.len();
                    let drop_n = if it.kind != Kind::Keep { n } else { 0 };
                    s.written(n, drop_n);
                }
            }
            if !ok {
                self.close();
                return;
            }
        }
    }
}

struct CountingWriter<'a, W> {
    inner: W,
    progress: &'a watch::Sender<u64>,
    written: u64,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for CountingWriter<'_, W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = res
            && n > 0
        {
            self.written = self.written.saturating_add(n as u64);
            let _ = self.progress.send_replace(self.written);
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Encodes and queues a successful `REPLY` frame on `out`.
///
/// Owner threads must not call this directly; use `Owner::reply_ok_published` so `stats.slow`
/// (`subs`, `flow`) is published before the reply reaches the socket.
pub fn reply_ok<T: Serialize>(out: &ConnOut, req: u64, body: &T) {
    out.frame(frame::encode_json(ty::REPLY, 0, &ReplyOk { req, ok: true, body }));
}

/// Encodes and queues an error `REPLY` frame on `out`.
///
/// Owner threads must not call this directly; use `Owner::reply_err_published` so any partial
/// state change is published before the reply reaches the socket.
pub fn reply_err(out: &ConnOut, req: u64, code: &str, message: impl Into<String>) {
    reply_wire_err(out, req, WireError::new(code, message));
}

/// Encodes and queues a structured error `REPLY` frame on `out` (e.g. `no_terminal` with `ended`).
pub fn reply_wire_err(out: &ConnOut, req: u64, error: WireError) {
    out.frame(frame::encode_json(ty::REPLY, 0, &ReplyErr { req, ok: false, error }));
}
