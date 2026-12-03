//! `terminals_follow` (protocol 1.8): the set of terminals, then an event each time it changes
//! (PROTOCOL.md "`terminals_follow`"; DESIGN.md "The terminal set as events").
//!
//! One lock holds the set a follower is told about and every follower: a terminal joins the set
//! and its `created` goes out under it, it leaves and its `closed` goes out under it, and a
//! follower's snapshot is read and its reply queued under it. So no terminal created or closed
//! around a `terminals_follow` is missed or told twice, and every follower hears the changes in
//! one order. Each terminal's own changes come from its owner thread (created before it serves,
//! exited and closed as it finishes), so a `created` comes before anything else about it.

use crate::out::{ConnOut, Kind, SubShared};
use crate::owner::{ConnId, TermRef, reply_ok};
use g3d_wire::frame::{self, ty};
use g3d_wire::msg::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};

pub struct Feed {
    inner: Mutex<Inner>,
    /// A follower whose terminal events not yet written would pass this many bytes is lagged
    /// (`--terminals-follow-queue`).
    max_queued: usize,
}

#[derive(Default)]
struct Inner {
    /// The terminals a follower is told about: announced `created` and not yet `closed`.
    live: BTreeMap<u32, Arc<TermRef>>,
    followers: HashMap<ConnId, Follower>,
}

struct Follower {
    out: Arc<ConnOut>,
    /// Its terminal events' bytes queued and not yet written.
    shared: Arc<SubShared>,
    /// Fell behind past the bound: told `terminals_lagged`, and nothing more until it follows
    /// again.
    lagged: bool,
}

impl Feed {
    pub fn new(max_queued: usize) -> Self {
        Self { inner: Mutex::new(Inner::default()), max_queued }
    }

    /// `terminals_follow`: replies the set as it is now and follows from that moment (again: a
    /// fresh set, and a lagged follower hears events again).
    pub fn follow(&self, conn: ConnId, out: &Arc<ConnOut>, req: u64) {
        let mut g = self.inner.lock().unwrap();
        let terminals = g.live.values().map(|t| t.info.lock().unwrap().clone()).collect();
        reply_ok(out, req, &TerminalsFollowReply { terminals });
        // A fresh count, too: what an earlier follow left queued is the client's to read, not
        // this one's to be lagged for.
        g.followers.insert(conn, Follower { out: out.clone(), shared: Arc::new(SubShared::counted()), lagged: false });
    }

    /// `terminals_unfollow`, and the connection's end. Whether it followed.
    pub fn unfollow(&self, conn: ConnId) -> bool {
        self.inner.lock().unwrap().followers.remove(&conn).is_some()
    }

    /// Whether connection `conn` follows the set (it hears a namespace's end in a `namespace`
    /// event, not an `ERROR`).
    pub fn follows(&self, conn: ConnId) -> bool {
        self.inner.lock().unwrap().followers.contains_key(&conn)
    }

    /// A terminal is serving: it joins the set, and followers hear `created` with its `list`
    /// entry. Its owner thread calls this before anything else of the terminal can be said.
    pub fn created(&self, t: &Arc<TermRef>) {
        let mut g = self.inner.lock().unwrap();
        let info = t.info.lock().unwrap().clone();
        g.live.insert(t.handle, t.clone());
        self.tell(&mut g, &TerminalChange::Created(info));
    }

    /// Its program exited (`code` or `signal`, at `seq`, as the `exit` event says it).
    pub fn exited(&self, t: &TermRef, code: Option<i32>, signal: Option<String>, seq: u64) {
        let mut g = self.inner.lock().unwrap();
        if g.live.contains_key(&t.handle) {
            let ev = TerminalChange::Exited { id: t.id.clone(), handle: t.handle, code, signal, seq };
            self.tell(&mut g, &ev);
        }
    }

    /// It is gone: it leaves the set, and followers hear `closed`, its last event. One that was
    /// never announced (its start failed) is not told.
    pub fn closed(&self, t: &TermRef) {
        let mut g = self.inner.lock().unwrap();
        if g.live.remove(&t.handle).is_some() {
            self.tell(&mut g, &TerminalChange::Closed { id: t.id.clone(), handle: t.handle });
        }
    }

    fn tell(&self, g: &mut Inner, change: &TerminalChange) {
        if g.followers.is_empty() {
            return;
        }
        let bytes = frame::encode_json(ty::EVENT, 0, &Event::Terminal(change.clone()));
        for f in g.followers.values_mut() {
            self.send(f, &bytes);
        }
    }

    fn send(&self, f: &mut Follower, bytes: &[u8]) {
        if f.lagged {
            return;
        }
        if f.shared.queued.load(SeqCst) + bytes.len() > self.max_queued {
            // Not counted: it is the last thing this follower hears until it follows again.
            f.out.frame(frame::encode_json(ty::EVENT, 0, &Event::TerminalsLagged));
            f.lagged = true;
            return;
        }
        f.out.sub_frame(&f.shared, Kind::Keep, bytes.to_vec(), None);
    }

    /// The namespace is leaving (`reason`, one of `exit_reason`'s words): every follower hears
    /// `closed` for each terminal still in the set (a lagged one hears none), then a `namespace`
    /// event. Returns their queues, for the caller to close once any status document is queued
    /// behind.
    pub fn farewell(&self, reason: &str) -> Vec<Arc<ConnOut>> {
        let mut g = self.inner.lock().unwrap();
        let left: Vec<Arc<TermRef>> = std::mem::take(&mut g.live).into_values().collect();
        for t in &left {
            self.tell(&mut g, &TerminalChange::Closed { id: t.id.clone(), handle: t.handle });
        }
        let bye = Event::Namespace { exiting: true, exit_reason: Some(reason.to_owned()) };
        let bytes = frame::encode_json(ty::EVENT, 0, &bye);
        g.followers
            .values()
            .map(|f| {
                f.out.frame(bytes.clone());
                f.out.clone()
            })
            .collect()
    }
}
