//! `terminals_follow` (protocol 1.8): the set of terminals, then an event each time it changes
//! (PROTOCOL.md "`terminals_follow`"; DESIGN.md "The terminal set as events").
//!
//! One lock holds the set a follower is told about and every follower: a terminal joins the set
//! and its `created` goes out under it, it leaves and its `closed` goes out under it, and a
//! follower's snapshot is read and its reply queued under it. So no terminal created or closed
//! around a `terminals_follow` is missed or told twice, and every follower hears the changes in
//! one order. Each terminal's own changes come from its owner thread (created before it serves,
//! exited and closed as it finishes), so a `created` comes before anything else about it.

use crate::out::{ConnOut, Kind, SubShared, reply_ok};
use crate::owner::{ConnId, TermRef};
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
    /// The namespace is leaving: its `namespace` event, which a follow from now on hears right
    /// after its reply.
    left: Option<Vec<u8>>,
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
        // A follow that comes as the namespace leaves (the set is empty by then) hears it too.
        if let Some(bye) = &g.left {
            out.frame(bye.clone());
        }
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

    /// It is gone: `leave` takes it out of the registry and it leaves the set, both under this
    /// lock, and followers hear `closed`, its last event. A `create` that reuses its id can't be
    /// announced in between (its owner thread's `created` waits for this lock), so a follower
    /// hears the old terminal's `closed` before the new one's `created`, and by then `list` no
    /// longer has the old one. One that was never announced (its start failed) is not told.
    pub fn closed(&self, t: &TermRef, leave: impl FnOnce()) {
        let mut g = self.inner.lock().unwrap();
        leave();
        if g.live.remove(&t.handle).is_some() {
            self.tell(&mut g, &TerminalChange::Closed { id: t.id.clone(), handle: t.handle });
        }
    }

    /// (1.13) Its label becomes `label`: `persist` (the holder's copy) runs and followers hear
    /// `labeled`, all under this lock, so two `set_label`s race to one order everywhere. A label it
    /// already has changes nothing and tells no one; a terminal not in the set (not announced yet,
    /// or closed) is told by its `created` or not at all. Whether it changed.
    pub fn labeled(&self, t: &TermRef, label: &str, persist: impl FnOnce()) -> bool {
        let mut g = self.inner.lock().unwrap();
        {
            let mut i = t.info.lock().unwrap();
            if i.label == label {
                return false;
            }
            i.label = label.to_owned();
        }
        persist();
        if g.live.contains_key(&t.handle) {
            let ev = TerminalChange::Labeled { id: t.id.clone(), handle: t.handle, label: label.to_owned() };
            self.tell(&mut g, &ev);
        }
        true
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
        // A follower with nothing waiting always gets the next event, whatever the bound (even 0):
        // it lags only when it is behind.
        let queued = f.shared.queued.load(SeqCst);
        if queued > 0 && queued + bytes.len() > self.max_queued {
            // Not counted: it is the last thing this follower hears until it follows again.
            f.out.frame(frame::encode_json(ty::EVENT, 0, &Event::TerminalsLagged));
            f.lagged = true;
            return;
        }
        f.out.sub_frame(&f.shared, Kind::Keep, bytes.to_vec(), None);
    }

    /// The namespace is leaving (`reason`, one of `exit_reason`'s words): every follower hears
    /// `closed` for each terminal still in the set (a lagged one hears none), then a `namespace`
    /// event. A follow after this hears that event right after its reply. Returns the followers
    /// told, the one list the caller goes by (who gets no `ERROR` `exiting`; whose queue it closes
    /// once any status document is queued behind).
    pub fn farewell(&self, reason: &str) -> Vec<(ConnId, Arc<ConnOut>)> {
        let mut g = self.inner.lock().unwrap();
        let left: Vec<Arc<TermRef>> = std::mem::take(&mut g.live).into_values().collect();
        for t in &left {
            self.tell(&mut g, &TerminalChange::Closed { id: t.id.clone(), handle: t.handle });
        }
        let bye = Event::Namespace { exiting: true, exit_reason: Some(reason.to_owned()) };
        let bytes = frame::encode_json(ty::EVENT, 0, &bye);
        let told = g
            .followers
            .iter()
            .map(|(id, f)| {
                f.out.frame(bytes.clone());
                (*id, f.out.clone())
            })
            .collect();
        g.left = Some(bytes);
        told
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The events a queue holds, by name and change (`terminal:closed`, `namespace`, `reply`).
    fn names(out: &ConnOut) -> Vec<String> {
        out.queued_frames()
            .iter()
            .map(|b| {
                let v: serde_json::Value = serde_json::from_slice(&b[frame::HEADER_LEN..]).unwrap();
                match (v["ev"].as_str(), v["change"].as_str()) {
                    (Some(ev), Some(ch)) => format!("{ev}:{ch}"),
                    (Some(ev), None) => ev.to_owned(),
                    _ => "reply".to_owned(),
                }
            })
            .collect()
    }

    /// (1.13) A label change is told to followers once, in order; the same label again, or one on a
    /// terminal not in the set, tells nothing (and the holder's copy is written only on a change).
    #[test]
    fn labeled_tells_a_change_once_and_only_for_a_terminal_in_the_set() {
        let (x, y) = (TermRef::for_test("x", 7), TermRef::for_test("y", 8));
        let feed = Feed::new(1 << 20);
        let a = ConnOut::new();
        feed.follow(1, &a, 1);
        feed.created(&x);
        let mut persisted = 0;
        assert!(feed.labeled(&x, "builder", || persisted += 1));
        assert!(!feed.labeled(&x, "builder", || persisted += 1), "the same label is no change");
        assert!(feed.labeled(&x, "", || persisted += 1), "a clear is a change");
        // Not announced yet: its label is kept (its `created` will carry it) but nobody is told.
        assert!(feed.labeled(&y, "later", || persisted += 1));
        assert_eq!(persisted, 3);
        assert_eq!(names(&a), ["reply", "terminal:created", "terminal:labeled", "terminal:labeled"]);
        feed.created(&y);
        let last = a.queued_frames().pop().unwrap();
        let ev: Event = serde_json::from_slice(&last[frame::HEADER_LEN..]).unwrap();
        let Event::Terminal(TerminalChange::Created(info)) = ev else { panic!("{ev:?}") };
        assert_eq!(info.label, "later");
        assert_eq!(x.info.lock().unwrap().label, "");
    }

    /// The leave sweeps what is still in the set: a follower hears `closed` for it, then the
    /// `namespace` event; a lagged one only the event; one that follows after it, its reply (an
    /// empty set) and the event.
    #[test]
    fn farewell_closes_what_is_left_and_a_lagged_follower_hears_only_the_end() {
        // A bound one `created` fits under and two don't, while two `closed` do: no writer drains
        // these queues.
        let (x, y) = (TermRef::for_test("x", 7), TermRef::for_test("y", 8));
        let created = Event::Terminal(TerminalChange::Created(x.info.lock().unwrap().clone()));
        let feed = Feed::new(frame::encode_json(ty::EVENT, 0, &created).len() + 1);
        let (a, lagged) = (ConnOut::new(), ConnOut::new());
        feed.follow(1, &lagged, 1);
        feed.created(&x);
        feed.created(&y);
        assert_eq!(names(&lagged), ["reply", "terminal:created", "terminals_lagged"]);
        feed.follow(2, &a, 1);
        let told = feed.farewell(g3d_wire::exit_reason::STOP);
        assert_eq!(told.iter().map(|(id, _)| *id).collect::<std::collections::BTreeSet<_>>(), [1, 2].into());
        assert_eq!(names(&a), ["reply", "terminal:closed", "terminal:closed", "namespace"]);
        assert_eq!(names(&lagged), ["reply", "terminal:created", "terminals_lagged", "namespace"]);
        let late = ConnOut::new();
        feed.follow(3, &late, 1);
        assert_eq!(names(&late), ["reply", "namespace"]);
    }
}
