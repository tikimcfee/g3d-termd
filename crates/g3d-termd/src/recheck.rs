//! `g3d-termd --check-holder-record <fd>`: what a holder upgrade's new binary runs before anything
//! is irreversible (DESIGN.md, "Upgrading the holder"). It reads the running holder's record as
//! the new holder would resume from it: the format (record.rs), every fd it names, and, for the
//! record written after the handoff, every terminal's handoff blob as the new brain would restore
//! it (exact at the terminal's mark). It answers on stdout with one JSON line, `{"ok": true,
//! "version", "engine", "hold", "record"}`, or `{"ok": false, "error"}` and exit status 1.

use crate::blob;
use g3d_hold::record;
use rustix::fd::{FromRawFd, OwnedFd};
use serde_json::json;

pub fn run(fd: i32, engine: &str) -> ! {
    match check(fd, engine) {
        Ok(()) => {
            println!(
                "{}",
                json!({"ok": true, "version": crate::VERSION, "engine": engine, "hold": g3d_hold::HOLD, "record": record::FORMAT})
            );
            std::process::exit(0);
        }
        Err(e) => {
            println!("{}", json!({"ok": false, "error": e}));
            std::process::exit(1);
        }
    }
}

fn validate_trees(rec: &record::Record) -> Result<(), String> {
    if g3d_hold::tree::Trees::from_json(&rec.trees).is_none() {
        return Err("the record's process trees".into());
    }
    for t in &rec.terms {
        if g3d_hold::tree::Tree::from_json(&t.tree).is_none() {
            return Err(format!("terminal {}'s process tree", t.id));
        }
    }
    for c in &rec.closing {
        if g3d_hold::tree::Tree::from_json(&c.tree).is_none() {
            return Err(format!("closing terminal {}'s process tree", c.id));
        }
    }
    for l in &rec.leftovers {
        if g3d_hold::tree::Tree::from_json(&l.tree).is_none() {
            return Err(format!("leftover {}'s process tree", l.id));
        }
    }
    Ok(())
}

fn check(fd: i32, engine: &str) -> Result<(), String> {
    // SAFETY: the fd the holder passed on the command line; nothing else owns it here.
    let rfd = unsafe { OwnedFd::from_raw_fd(fd) };
    let bytes = g3d_hold::shm::read(&rfd).map_err(|e| format!("the record (fd {fd}): {e}"))?;
    let major = record::FORMAT[0];
    // Test hook: a candidate that reads only the next format major (the incompatible-record gate).
    #[cfg(feature = "test-hooks")]
    let major = match std::env::var("G3D_TERMD_TEST_RECORD_MAJOR_FILE") {
        Ok(p) if crate::test_hooks_armed() && std::path::Path::new(&p).exists() => major + 1,
        _ => major,
    };
    let rec = record::decode_as(&bytes, major)?;
    record::check_fds(&rec)?;
    validate_trees(&rec)?;
    if !rec.handoff {
        return Ok(());
    }
    // The handoff: each live terminal's newest blob brings it back exact, at its mark.
    // SAFETY: borrowing the marks fd the record names for a read-only mapping.
    let marks = unsafe { rustix::fd::BorrowedFd::borrow_raw(rec.marks) };
    let marks = rustix::io::dup(marks).map_err(|e| format!("seq_marks: {e}"))?;
    let page = g3d_hold::shm::read(&marks).map_err(|e| format!("seq_marks: {e}"))?;
    for t in rec.terms.iter().filter(|t| t.master.is_some() && t.exit.is_none()) {
        let at = t.slot as usize * g3d_hold::MARK_BYTES;
        let mark = page
            .get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
            .ok_or_else(|| format!("terminal {}'s slot {} is past seq_marks", t.id, t.slot))?;
        let newest = t.snaps.first().ok_or_else(|| format!("terminal {} was not handed over", t.id))?;
        // SAFETY: as above, a dup of an fd the record names.
        let b = rustix::io::dup(unsafe { rustix::fd::BorrowedFd::borrow_raw(*newest) })
            .map_err(|e| format!("terminal {}'s blob: {e}", t.id))?;
        let blob = blob::read(&b).map_err(|e| format!("terminal {}'s handoff: {e}", t.id))?;
        if !blob.handoff || blob.id != t.id || blob.seq != mark {
            return Err(format!(
                "terminal {}'s newest blob is not its handoff at its mark (handoff {}, id {:?}, seq {} vs {mark})",
                t.id, blob.handoff, blob.id, blob.seq
            ));
        }
        if blob.kind == blob::KIND_SNAPSHOT && blob.engine != engine {
            return Err(format!("terminal {}'s snapshot is {}; this build restores {engine}", t.id, blob.engine));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_trees;
    use g3d_hold::record::{Closing, Leftover, Record, Restarts, Term};
    use serde_json::json;

    fn sample_record() -> Record {
        Record {
            version: "g3d-termd/0.1.0".into(),
            hold: g3d_hold::HOLD,
            instance: "inst".into(),
            started_at: 0,
            generation: 1,
            restarts: Restarts::default(),
            upgrades: 0,
            next_handle: 2,
            max_terminals: 16,
            nofile: 1024,
            listener: 3,
            lock: 4,
            marks: 5,
            trees: json!({"mode": "session", "why": "test"}),
            brain_leaves: 1,
            handoff: false,
            terms: vec![Term {
                handle: 1,
                slot: 0,
                id: "a".into(),
                pid: 100,
                master: Some(6),
                meta: json!({}),
                exit: None,
                ended_at: None,
                tree: json!({"session": 100}),
                killed: false,
                snaps: vec![],
                released: false,
            }],
            closing: vec![Closing {
                handle: 2,
                id: "b".into(),
                tree: json!({"session": 101}),
                elapsed_ms: 0,
                stage: 0,
                steps: vec![],
            }],
            leftovers: vec![Leftover { handle: 3, id: "c".into(), pid: 102, tree: json!({"session": 102}), since: 0 }],
            ended: Vec::new(),
        }
    }

    #[test]
    fn validate_trees_rejects_malformed_record_term_closing_or_leftover_trees() {
        validate_trees(&sample_record()).unwrap();

        let mut r = sample_record();
        r.trees = json!({"mode": "unknown"});
        assert!(validate_trees(&r).is_err());

        let mut r = sample_record();
        r.terms[0].tree = json!({"bogus": 1});
        assert!(validate_trees(&r).unwrap_err().contains("terminal a"));

        let mut r = sample_record();
        r.closing[0].tree = json!({"bogus": 2});
        assert!(validate_trees(&r).unwrap_err().contains("closing terminal b"));

        let mut r = sample_record();
        r.leftovers[0].tree = json!({"bogus": 3});
        assert!(validate_trees(&r).unwrap_err().contains("leftover c"));
    }
}
