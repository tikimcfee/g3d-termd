# g3d-termd: design

`g3d-termd` is a terminal multiplexer daemon. It owns every terminal's PTY and process tree plus
one libghostty-vt `Terminal` per terminal, so it holds the canonical screen and exact scrollback,
and it outlives every client that drives it. Clients reach it over the public socket protocol in
[PROTOCOL.md](./PROTOCOL.md): `g3d` (this repository's client: attach from any real terminal,
watch, create, type, paste), and programs built on the protocol, such as rmuxai's `agent-termd`
(its terminal backend, on the `g3d` and `g3d-wire` crates) and glyph3d-rs's `termd-client`
(a native wall of terminals, with its own codec). Nothing in the daemon knows which client it is
talking to.

The design was built in stages. S1 was the first daemon: one process, the protocol, the `g3d`
client. "termd ready" split it into a [holder and brain](#holder-and-brain), and gave terminals a
designed [environment](#environment), audited [defaults](#defaults) and a [status](#status) stream;
then came [process trees](#process-trees) and the holder's own re-exec. The "as built" sections
below say what the code has and where it departs from the design; the sections after them are the
design and its reasons.

## S1 as built (2026-11-12)

What the first daemon had, and where it departs from the plan below:

- **Daemon** (`crates/g3d-termd`): everything in PROTOCOL.md 1.0 (`raw`, `view`,
  `capture`; `cells` answers `unsupported`). Paths: socket and log follow the namespace rule;
  `G3D_TERMD_DIR` overrides both (tests keep their daemons in scratch directories with it). A socket path over 100 bytes is refused at start. `kill` ends the
  terminal's whole process tree by the close rule ([Process trees](#process-trees)). The test hooks exist only in a build with the cargo feature
  `test-hooks` (the tests' alone: `cargo test --features g3d-termd/test-hooks`; `make` and release
  builds have none), armed by `G3D_TERMD_TEST_HOOKS=1`: an `INPUT`
  of one magic string panics that terminal's owner thread (the panic-boundary test), another stops
  the brain's heartbeat (the watchdog test); a resize to one magic size fails as a size the emulator
  could not make room for (the refused-resize test: libghostty refuses no size in range but by
  running out of memory); a `create` of one magic id gets no owner thread, as when the brain has no
  descriptor or thread left for one (the orphaned-create test), and one of another is asked of the
  holder while every descriptor the brain may have is taken (the lost-PTY test); `G3D_TERMD_TEST_BRAIN_FAIL_FILE` makes a brain exit at
  start while that file exists (the crash-loop test); `G3D_TERMD_TEST_BRAIN_HANG_FILE` parks a
  brain before serving while that file exists (or pauses for `<ms>` when the file holds a positive
  integer, for the wedged-brain and starting-brain rescue tests); `G3D_TERMD_TEST_ENGINE_FILE` names the engine
  a brain reports (the cross-engine handoff test); while the file `G3D_TERMD_TEST_HOLDER_FULL_FILE`
  names exists, the holder's descriptor table is full for each read of its brain's link (the
  unsaved-screen test; `g3d-hold`'s own `test-hooks` feature, which `g3d-termd`'s turns on);
  `G3D_TERMD_TEST_SESSION_ENV_FILE` stands in for
  the user manager (the environment test); `G3D_TERMD_TEST_CANDIDATE_DIES_FILE` makes an upgrade's
  candidate die 100 ms after it says `ready` (the died-after-commit test); `G3D_TERMD_TEST_COMMIT_HOLD_FILE`
  (and optional `G3D_TERMD_TEST_COMMIT_ENTERED_FILE`, FIFOs) holds a committing brain before exit
  after flushing `ERROR restart` (the commit-window `SIGKILL` and `SIGTERM` tests); `G3D_TERMD_TEST_RECORD_MAJOR_FILE`
  makes `--check-holder-record` read only the next record format (the incompatible-record test);
  `G3D_TERMD_TEST_REAP_FIRST` names a message (`exit_namespace`, `ready`) the holder leaves unread
  in a brain's or candidate's link until it has reaped that process (it peeks, and reads only what
  comes before; the stop-read-after-exit and dead-candidate tests); `G3D_TERMD_TEST_SEND_FULL=<n>`
  makes a process's first n hold-link sends with fds fail with `EMSGSIZE`, as macOS fails them
  while the peer hasn't read (the link-full test); `G3D_TERMD_TEST_SEND_REFUSE=<name>:<n>` makes
  the holder's send of that message with more than n fds fail with `EINVAL` (the refused-send
  tests); `G3D_TERMD_TEST_HOLD_2_3=1` lowers the holder's advertised hold minor to `2.3` (the
  mixed-version brain-only upgrade test); `G3D_TERMD_TEST_STRIP_CREATED_AT_FILE` omits
  `created_at` from restored terminal metadata while that file exists (the pre-1.10 restore test);
  `G3D_TERMD_TEST_CANDIDATE_HOLD_FILE` (and optional `G3D_TERMD_TEST_CANDIDATE_ENTERED_FILE`, FIFOs)
  pauses an upgrade candidate after `terms_done` validation before sending `ready` (aborted-upgrade
  and cut-backstop tests); and `G3D_TERMD_TEST_ABANDON_NO_WAIT_FILE` skips `Owner::abandon`'s wait
  for `Exited` so `finish(None)` sends `release` while the killed program is still alive (the
  release-before-exit test).
  The scrub removes these from programs' environments.
  `exit` carries a signal by name. `on_xtversion` answers `g3d-termd <version>`.
- **Client** (`crates/g3d`): `attach` (raw tty, query filter, `Ctrl-\` twice to detach,
  `--take` owns the size and follows `SIGWINCH`), `watch` (`Ctrl-C` or the detach chord
  quits), `ls`, `new` (starts the daemon if needed), `capture`, `kill`, `stop`. Attach
  subscribes `flow: "lossy"` even with `--take`, so a slow tty never stalls the program.
  When another client takes the terminal, `attach --take` ends with exit code 3 (`[another client took
  <id>; attach again]`): its window no longer sets the size, so its raw view would wrap
  wrong, and the non-zero status keeps callers from treating demotion as a clean detach (exit 0).
  A plain `attach` stays through ownership changes.
- **Gates**: see [CHECKS.md](./CHECKS.md).
- **Not done in S1**: the resize-at-a-live-prompt comparison against a client's emulator
  (the "resize clearing prompt lines" risk below), and `g3d attach` under vim and Claude Code
  by hand (the query-filter coverage risk) — both are for the operator to try. Packed cells
  (`cells`) are not built (hot upgrade was a later stage, and is built: below).
- **Designed after S1:** the holder/brain split is built ([below](#holder-and-brain-as-built-2026-11-12)),
  and so are the environment policy and the defaults audit's decisions
  ([below](#environment-and-defaults-as-built-2026-11-12)), and so is protocol 1.1's status stream
  with everything that renders it ([below](#status-as-built-2026-11-12)), and so are process trees
  and the holder's re-exec ([Process trees and the holder's re-exec as built](#process-trees-and-the-holders-re-exec-as-built-2026-11-14)).
  Not built yet: the config file's settings (`termd.toml` exists and carries `[env]` only; every
  other setting is a flag) and `g3d config`.
- **macOS (darwin-arm64)** builds and passes every termd gate, process trees and the holder's
  re-exec included ([Linux and macOS](#linux-and-macos); MACOS.md has what macOS does differently
  and the measurements).

## Holder and brain as built (2026-11-12)

What the code has of [Holder and brain](#holder-and-brain), and where it departs from it.

**The holder** is `crates/g3d-hold`: 3,734 lines in eight files (3,113 without comments and blank
lines, its unit tests included): `holder.rs` (the loop, 1,970), `tree.rs` (process trees, 330),
`record.rs` (the holder record, 243), `spawn.rs` (the PTY and the fork, 224), `link.rs` (the hold
link's framing and fd passing, 137), `shm.rs` (memfd / `shm_open`, 95), `log.rs` (85) and `lib.rs`.
It depends on `rustix`, `libc`, `g3d-wire` (the frame codec), `serde` and `serde_json`; Cargo keeps
libghostty and tokio out. That is more than "tiny": most of it is the brain's supervision, the
upgrade handshakes (the brain's and its own re-exec) and the close rule, which have to live in the
process that outlives the brain. Its whole job, and nothing else:

1. the namespace: the lock (holding its pid), the listening socket, daemonizing (a systemd user
   service, else the double fork), the hourly `utimes` re-stamp of both, `PR_SET_NAME` `g3d-termd`;
2. the shells: spawning on a PTY when the brain asks (`IUTF8`, the slave opened before
   `TIOCSWINSZ`, every signal disposition and the mask reset, the soft `RLIMIT_NOFILE` put back (its own
   raised at start: [Open files](#open-files)),
   `close_range`, `execve` with the brain's environment and `PATH` lookup in it, the exec error back
   through a close-on-exec pipe), reaping (and, Linux, the terminals' orphans: it is their
   subreaper), keeping each master fd and exit status until the brain releases the terminal, and
   each terminal's process tree: its cgroup leaf or its session, the close rule on `kill`, what an
   ended program left running ([Process trees](#process-trees));
3. the store: each terminal's newest two blobs, and the `seq_marks` page, handed to every brain;
4. the brain: start, restart after a crash (`--brain-restart-delay-ms` 100, `--brain-start-burst`
   5 in `--brain-start-interval` 10 s), failed (retried after `--brain-failed-backoff` 30 s doubling
   to `--brain-failed-backoff-max` 600 s, at once on `SIGHUP`; while failed it answers every
   connection with `ERROR brain_failed` naming the last exit, the log and its pid), the watchdog
   (`--brain-watchdog` 30 s: `SIGABRT`, `SIGKILL` 5 s later), and the upgrade handshake
   (`--upgrade-deadline` 10 s), its own re-exec included ([Versions between holder and
   brain](#versions-between-holder-and-brain));
5. the end: `SIGTERM` (the brain is asked to `shutdown`, so subscribers get `exit` + `closed`; the
   holder ends every tree itself if the brain hasn't ended in `--kill-grace` + 2 s), a brain's
   `exit_namespace` (`stop`, idle exit), or idle with no brain and no terminals: every tree, and
   every leftover, gets the close rule, and the holder exits once they are empty (an event: a leaf's
   `cgroup.events`, a reap), `--kill-grace` + 2 s at the latest.

The holder's sends to a brain never fail silently. A full link waits for room, and macOS says
full for a send with fds with `EMSGSIZE`: XNU shrinks a unix stream sender's limit (8 KiB) by what
the peer hasn't read and refuses fds past it with `EMSGSIZE`, ahead of its would-block test
(`link::is_full`; the brain's blocking sends wait the same way; `ENOBUFS` and `ENOMEM`, the kernel
short of memory for now, wait too). Taken for a broken link, that once stopped a handover to a
starting brain midway, at every restart. A link woken as writable whose send still says full is
logged once (the wake and the send disagree). A message with fds goes in two steps, its frame
header alone with the fds first, so a refusal there means none of it went and it can go again in
a lesser form: a terminal without its saved screens (it starts blank); a started program's PTY not
at all (the brain hangs it up). Anything else the link can't carry (a terminal refused even with
its PTY alone, a welcome, a peer whose end is gone), and any failure after part of a message, is
logged with its errno and the brain killed: a crash the holder counts and restarts from, and in
the end `brain_failed`, never a brain waiting forever or serving short of a terminal the holder
counts as its. An upgrade's candidate is handed every terminal or is killed (the upgrade aborts).
A brain logs at its start any descriptor it inherited beyond stdio and its link.

How a brain's exit is taken (the end, a handoff, a watchdog kill, or a crash) is decided on
everything it wrote before it exited: when `waitpid` returns a brain or a candidate, the holder
first reads its link to the end (the process has gone, so nothing more can come) and handles what
is there. A wakeup reads the signal pipe first, and under load a brain's last message and its exit
arrive in the same one: before this, a `stop` whose `exit_namespace` was still unread was taken
for a crash, and the namespace restarted instead of leaving. Last words that tell the end, save a
screen or give a terminal up count; those that would start something for the process that is gone
do not (`hello`, `ready`: a dead candidate is never committed to; `upgrade`, `spawn`). A pid
`waitpid` has returned is never signalled again (it may be another process's by then; the record
check's included).

The watchdog judges a brain silent only after reading what waits on its link: timers are judged
before the link in a wakeup, and a holder that was itself stalled past the watchdog would
otherwise abort a healthy brain whose `alive` sat unread. Once it has sent `SIGABRT`, nothing the
brain wrote before the signal landed, read after, counts it alive again: the abort is the verdict,
and `SIGKILL` follows 5 s later whatever comes. So a brain must not catch `SIGABRT` (none does:
the default action ends it, with a core where cores are on); one stopped under a debugger that
holds the signal back is killed 5 s on.

It ignores `SIGINT`, `SIGQUIT`, `SIGTSTP` and `SIGPIPE`. Its panic hook logs, then aborts.

**The hold link** is a `socketpair(AF_UNIX, SOCK_STREAM)`; the brain gets its end as an inherited
fd (`g3d-termd --brain --hold-fd N`, plus every flag the holder was started with). Each message is
one frame in the public header with `flags` = the number of fds it carries and one JSON object
(`{"m": …}`); fds ride `SCM_RIGHTS` on the `sendmsg` that carries the frame's first byte, and the
reader queues them in order. A reader whose descriptor table is full gets the frame without its
fds, marked so, and the link carries on ([Open files](#open-files)). The holder's side is
non-blocking with an outgoing queue (a wedged brain cannot block it); the brain's is blocking. Messages, holder → brain: `welcome` (instance,
generation, holder pid and version, `candidate`; fds: the listener, `seq_marks`), `term` (handle,
slot, id, pid, the brain's opaque `meta`, the exit status if reaped; fds: the master, then the
stored blobs newest first), `terms_done`, `go`, `spawned`, `exited`, `candidate`, `commit`,
`upgrade_abort`, `shutdown`. Brain → holder: `hello` (hold `[2, 0]`, engine, version), `spawn` (the path to exec, argv, the whole environment, the cwd),
`kill`, `release`, `snapshot` (fd: the blob), `alive`, `upgrade`, `upgrade_cancel`, `handoff_done`,
`ready`, `upgrade_abort`, `exit_namespace`. Hold 2.2 adds `killed` (a close's report), `leftover`
and `leftover_gone`, `welcome`'s `trees`, `leftovers`, `upgrades` and `upgrade_failed`, and
`upgrade` and `candidate` with `holder` (its re-exec). Hold 2.3 adds the holder's answer to each
`snapshot`: `snapshot_kept` or `snapshot_lost` (no descriptor for it), with the terminal's handle
and the screen's `seq`. Hold 2.4 (and holder record 1.1, backward-compatible with 1.0 records) adds
the holder-retained bounded close ring (`--ended-ring`, default 256, clamped to at most 32,768 so
a full hold `welcome` fits inside `DEFAULT_MAX_FRAME`, keyed by `(id, created_at)`):
`welcome.ended`, `exited.{at_ms, id, created_at}` (authoritative over any brain `finish(None)`
placeholder), and `term.ended_at`, plus assigning and persisting a `created_at`
in terminal metadata when restoring a pre-1.10 terminal that lacked one. A minor only adds: the
holder sends 2.3/2.4 fields only to a brain whose `hello` advertises at least that minor, and a
newer brain under an older holder (a brain-only `g3d upgrade` before `g3d upgrade --holder`) reads
the older messages with defaults and still serves (recording closes for that brain's own lifetime
in memory only — entries do not survive a subsequent brain restart until the holder is upgraded
too). Hold 2.5 adds the brain's `meta` (`handle`, `set`): each key of `set` replaces that key of
the terminal's stored meta, which the next brain is handed in `term`, so what changes after
`spawn` (a terminal's label, protocol 1.13) survives a crash, an upgrade and a holder re-exec (the
holder record carries meta as it is). A brain under an older holder checks its minor and doesn't
send it: the label is that brain's only, and the log says so.

**Saving and restoring screens.**

- Each owner thread saves a blob (`crates/g3d-termd/src/blob.rs`) every `--snapshot-interval-ms`
  (2,000) while its `seq` has moved: a libghostty snapshot, LZ4-compressed (`lz4_flex`), in a new
  memfd sealed against writes, growth and shrinking (macOS: `shm_open` + `shm_unlink`). The header
  carries a magic, kind (snapshot, or VT repaint), the handoff flag, `seq`, the engine
  (`libghostty-vt/1.0.1 snapshot/1`), the terminal's id, the lengths and a CRC-32 (IEEE, from
  `crc32fast`; the design said CRC32C, and any CRC that catches a torn or wrong blob does). The
  format is frozen; `tests/fixtures/blob-v1-vt.bin` is its first fixture.
- **Departure: the holder creates `seq_marks` once**, at its start (8 bytes × `--max-terminals`
  8,192 = 64 KiB), and hands the same page to every brain, so a new brain reads the dead one's
  marks without a handoff. Slots are the holder's (a terminal keeps its slot for its life).
- **Finding: the mark goes before the read.** A brain `SIGKILL`ed while its owner thread is inside
  `read(2)` dies after the kernel has dequeued the bytes; a mark stored after the read would miss
  them, and they were lost uncounted (about 100 B in one run of four under a flood). Each read is
  now bounded by `FIONREAD` and the mark set to cover it first, then set exactly after. The count is
  exact unless the kill lands between the store and the syscall; then it overstates by bytes the
  next brain still reads (`seq` skips ahead, nothing is lost). The report never understates a loss.
- A starting brain restores each terminal from its newest blob that parses, passes the CRC, names
  the terminal and (for a snapshot) names its own engine; a VT repaint replays into a fresh
  emulator under any engine. `seq` resumes at `max(high-water, blob seq)`. A terminal is **exact**
  when its blob is at the high-water mark: an upgrade's handoff, and also a crash while the
  terminal had been quiet since its last snapshot. Only a terminal that is not exact gets the
  `SIGWINCH` nudge. Pending input rides only an exact handoff blob (at most once). The brain logs,
  per terminal, the snapshot's seq, the high-water mark and the unseen bytes, then a summary
  (`restored 3 terminal(s): 1 exact, 2 from snapshots, 0 blank; 512 B unseen`).

**Upgrade** works as designed, with these specifics: the old brain makes `create` answer `busy`
and stops accepting (connections wait in the backlog); an owner thread at its cut answers
`resize` and `kill` with `busy` and drops `INPUT` with an `error` event `busy` (at most once: input
the handoff did not carry is not kept). The candidate checks that every live terminal came back
exact and says `ready`, or `upgrade_abort` with the reason. After `commit` the old brain atomically
queues `ERROR restart` and marks `close_after_drain` behind everything already queued to each
connection (so a subscriber's stream ends exactly at the cut), waits event-driven on each writer's
`watch` flush notification (`SHUT_WR` sent, with `conn_task` exiting its read loop on flush instead
of waiting for the peer to close, leaving connections staying in `outs` until their writer finishes,
and a transport-only 1 s no-progress backstop `DRAIN_STALL_CAP` that restarts whenever bytes move
and logs any socket that stops draining with its `conn` id and sanitized `HELLO.client`; there is
no overall cap, so a reader trickling bytes faster than once a second holds `Committing` until it
finishes), and exits; the holder sends the candidate
`go` once it has reaped the old one. `end_namespace` uses the same event-driven flush drain. `commit` is the point of no return: a candidate that dies
after it is not a failed upgrade (the old brain has handed over and exits anyway) but a crash of
the next brain, which the holder restarts from the handoff blobs (every terminal exact); the log
says that, and `last_start` reads `crash` with the candidate's exit. On failure the asker gets an
`upgrade_failed` event on stream 0. `g3d upgrade [--binary PATH]` prints the new generation, or the failure; with the brain failed
it sends the holder `SIGHUP` instead and waits for a brain. `g3d upgrade --holder` replaces the
holder too ([as built](#process-trees-and-the-holders-re-exec-as-built-2026-11-14)).

**Nothing here is left unbuilt.** The hold link's decoder is fuzzed (`g3d-hold`,
`link::tests::the_reader_survives_any_bytes`: seeded streams of true messages, headers that lie
about their length, type or fds, payloads that are no message, and noise, cut anywhere; the reader
answers a message or an error, never a panic, which in the holder would end every shell: a frame
naming fds that had not arrived was the case the gate's hand-made break hit). (The brain's `oom_score_adj` +300 is set; process
trees and the holder's re-exec are built: [as built](#process-trees-and-the-holders-re-exec-as-built-2026-11-14).) (The status stream is built:
[Status as built](#status-as-built-2026-11-12).)

**Gates** (`crates/g3d-termd/tests/restart.rs`, each on a private socket):

- a brain `SIGKILL`ed during `seq 1 300000`: both shells alive with their handles and pids; a quiet
  terminal's screen back exactly; the flood's history holds every line up to the snapshot's `seq`
  and every line from the high-water mark on, so the gap is exactly the reported unseen bytes
  (positions computed from the subscriber's own stream); output after the restart has no gaps;
- `g3d upgrade` to a copy of the binary during the same flood: each connection ends with
  `ERROR restart` exactly at the cut, the new generation restores both terminals exact, all
  300,000 lines are in the terminal's history, and the quiet screen is identical;
- upgrades that fail (a candidate that exits, one never ready, a path that isn't a binary) leave the
  same brain serving the same connections; an upgrade to another engine hands over by VT repaint
  and reproduces the screen;
- a brain that exits at every start: `ERROR brain_failed` naming the holder's pid, the shell alive,
  then `SIGHUP` brings a brain back with the terminal; the watchdog aborts a brain that stops
  sending `alive`; the holder's death hangs every shell up, the brain leaves saying why, and
  nothing listens;
- `g3d attach` and `watch` ride a brain crash and an upgrade (`crates/g3d/tests/attach.rs`).

## Environment and defaults as built (2026-11-12)

What the code has of [Environment](#environment) and [Defaults](#defaults), and where it departs
from them.

**Who decides what.** The brain composes everything a program starts with (`crates/g3d-termd/src/env.rs`):
the base (the caller's, or the session's), the scrub, the fill, `termd.toml`, the request, termd's
own, the program's path and argv, the working directory. The holder execs exactly that: it no longer looks anything up in `PATH`, which
took a branch out of it. `argv[0]` without a slash is found in the composed environment's `PATH`,
or `confstr(_CS_PATH)` when it has none (what `execvp` does), an empty entry or a relative one
(`.`) being the program's working directory, as for `execvp` run there; not found is `spawn_failed` before
anything forks. The `create` reply and `list` show the resolved path first (`/usr/bin/sh`, not
`sh`), and the reply says `login` and `cwd`; a restored terminal keeps them in the holder's record
(`login` and `term` are new fields there, read with defaults from an older brain's record). The
record also keeps the terminal's tagged environment (`env`: each variable, its value and its
layer, what the `env` op answers; a few KB), so it survives a brain restart; a record an older
brain wrote has none, and `env` answers an empty list for it.

**Hold protocol 2.** `spawn` now carries the `path` to exec apart from `argv` (a login shell execs
`/bin/bash` as `-bash`), which a hold-1 holder would ignore and exec `-bash` from `PATH`: a changed
meaning, so a new major. A hold-1 holder stops a hold-2 candidate at its hello, and `g3d upgrade`
answers "upgrade failed; the running brain carries on" (tried: a namespace started by the previous
build, upgraded to this one; its shell kept running under the old brain). So a namespace started
before this change takes a restart (`g3d stop`, which ends its shells) to get the new environment.
A hold-2 holder now names the reason in the `upgrade_failed` it sends, and a holder of hold 2.2 or
later moves to a new hold major with `g3d upgrade --holder`; an older one still takes a restart.

**Settings** (flags on `g3d-termd`, passed to every brain):
`--env-source auto|daemon` (also `G3D_TERMD_ENV_SOURCE`, so a client's tests set it through the
environment they hand the daemon), `--env-manager-timeout-ms` 1000 (the
session source's wait, either platform's), `--env-scrub NAME|PREFIX*` (repeatable, adds to the
scrub), `--config PATH` (also `G3D_TERMD_CONFIG`; absolute; the tests point it into
their scratch directory so a person's own file never reaches them), `--shell PATH` (refused at start
unless an absolute path to an executable), `--login-shell true`, `--fill-locale true`, `--term
xterm-256color` (also the terminfo name the emulator answers with, stored per terminal). The
config file is `termd.toml`'s `[env]` only ([The config file](#the-config-file-termdtoml)); the
other settings stay flags. **One mechanism adds a name to the allowlist and exempts it from the
scrub: `termd.toml`'s `pass`** (no flag beside it), which a person edits without restarting the
daemon.

**Departures and details the design left open:**

- **The scrub's last group is `G3D_TERMD_*`**, a prefix, rather than `G3D_TERMD_DIR` and
  `G3D_TERMD_TEST_HOOKS` by name: it also covers `G3D_TERMD_ENV_SOURCE`, `G3D_TERMD_CONFIG` and
  every test hook's file variable. `G3D_TERMD_ID` and `G3D_TERMD_SOCKET` are layer 6's and set
  again after it.
- **Reaching the user manager from any starter.** `busctl --user` needs
  `DBUS_SESSION_BUS_ADDRESS` or `XDG_RUNTIME_DIR`; a daemon started without either (a client run
  from `env -i`, cron) would never reach the manager, and one started with a stale address (a
  bus from an earlier login) would fail to, and both fall back to the daemon's start values,
  which is the case the policy exists for. So termd finds the user bus from the uid, where
  `pam_systemd` puts it: when `/run/user/<uid>` exists and is the user's alone
  (`g3d::paths::user_runtime_dir`, which the socket rule shares), `busctl` gets
  `XDG_RUNTIME_DIR=/run/user/<uid>` and no `DBUS_SESSION_BUS_ADDRESS`; only without that
  directory does the starter's address count. `busctl` is found in the daemon's `PATH`, then `/usr/bin`,
  `/bin`. Measured here: `env -i busctl --user …` fails with "$DBUS_SESSION_BUS_ADDRESS and
  $XDG_RUNTIME_DIR not defined"; with `XDG_RUNTIME_DIR=/run/user/<uid>` it answers.
- **The policy is logged once at brain start** (`terminal environment: a caller's own when it
  sends one; else <the allowlist>, each from <the source> at every create …`, and `termd.toml
  <path>: …`, after the session source is probed off the async threads), and **which source a
  no-caller `create` used is logged when it changes** (`terminal environment: the session's from
  the systemd user manager` / `the daemon's start values: <why>`). The status document's
  `daemon.env` names the source and the config file's state (with a warning while the session
  source is unreachable or the file is bad). A source that stops answering costs each no-caller
  `create` up to the timeout, then falls back; a caller's `create` never asks it.
- **`SHELL`.** With no `argv`, a request's `env` `SHELL` is the shell that runs (an absolute path
  to an executable, else `bad_request`), so `$SHELL` names the running shell as `login(1)` and tmux
  mean it (vim's `:sh` and scripts read it). Otherwise the shell is chosen as designed (`--shell`,
  else the passwd entry's when it is an executable, else the base's `$SHELL` when it is an absolute
  path to an executable, else `/bin/sh`). The chosen shell becomes `SHELL` for every terminal, an
  explicit `argv` included (`login(1)` sets it regardless of what runs); with an `argv`, a
  request's own `SHELL` is only the variable, as any layer-4 value.
- **The account** (`HOME`, `USER`, `LOGNAME`) is filled from the user database where the base
  has none (an empty value is none): a no-caller base never has them (the allowlist leaves them to
  the fill), so a terminal a shell-less client opens always gets passwd's, whatever the daemon's starter had
  (a scratch harness's `HOME`); a caller's own are its subshell's, as in screen and tmux. `PATH`
  likewise: login(1)'s (`/etc/login.defs`' `ENV_PATH` on Linux, which shadow's and util-linux's
  `login` read, else util-linux's `/usr/local/bin:/bin:/usr/bin`; macOS `login`'s `_PATH_DEFPATH`,
  `/usr/bin:/bin`), never the session source's, which is the profile's job in the login shell
  (`pass = ["PATH"]` takes the session's instead).
- **The working directory.** A `cwd` with a `.` or `..` component (POSIX forbids them in `PWD`,
  and a shell that finds them discards `PWD`) becomes the directory's real path, in `PWD` and in
  the reply; any other keeps its spelling, so a symlink's name stays.
- **Limits** are counted as the kernel counts them: a value's limit (`MAX_ARG_STRLEN`, 128 KiB)
  is on the whole `NAME=value` string and its NUL, and the total adds a pointer per string and per
  list end, as `ARG_MAX` counts them (on macOS too). The total is this host's `ARG_MAX`
  (`sysconf(_SC_ARG_MAX)`, read once: on Linux a quarter of the stack limit, 2 MiB at the usual
  8 MiB, capped at the kernel's own ceiling of 6 MiB, `_STK_LIM / 4 * 3` in fs/exec.c; macOS's
  1 MiB), so whatever a shell here can exec, `g3d new` from it can start too, as screen and tmux
  started from that shell would. A value one byte under the old documented maximum used to pass
  the check and fail at `execve` with `E2BIG`.
- **A set locale that doesn't give UTF-8** (it doesn't load, or its charset isn't UTF-8: checked
  per `create` with `newlocale` and `nl_langinfo(CODESET)`) starts as asked, and is said: in the
  log when the problem changes, and in the status document's `daemon.env.warnings` while it is
  the last terminal's.
- **Locale.** "Set" means non-empty (POSIX treats an empty value as unset). A request whose `env`
  names `LANG`, `LC_ALL` or `LC_CTYPE`, even to remove it (`null`), gets no fill: it chose. The fill
  is checked once at brain start with `newlocale(LC_CTYPE_MASK, …)`; macOS asks
  `defaults read -g AppleLocale` (on an Apple Silicon Mac, `en_US` gives `en_US.UTF-8`), falling back to
  `C.UTF-8` when the user's locale doesn't load.
- **A missing home** starts the program in `/`, as `login(1)` does ("No home directory, logging in
  with HOME=/"), rather than failing the `create`.
- **`g3d new`** sends its own working directory unless `--cwd` (tmux's `new-session` starts in the
  client's directory too), and **its whole environment as `env_base`** (`g3d::env::caller_env`),
  leaving out, with a note on stderr, what the protocol can't carry (a name outside
  `[A-Za-z_][A-Za-z0-9_]*`, bash's exported functions among them; a name or value that isn't
  UTF-8; a variable over `execve`'s per-string limit). `--clean` sends none: the no-caller rule.
  `-e NAME=VALUE` sets a name in the request's `env`; `-e NAME` passes this shell's `NAME`, or
  removes it when this shell has none (docker's `-e NAME` passes; with no value here the
  terminal has none either); a `NAME` whose value here isn't UTF-8 is an error, since the
  person asked for it by name. A request larger than the daemon's `max_frame` is refused by
  `g3d` before it is sent (`too_large`) rather than ending its connection; `g3d paste` streams a
  paste of any size in chunks ([Keys and paste](#keys-and-paste-protocol-12)). `g3d env <id> [--json]` prints the effective environment, each line
  its source (and `via`) then `NAME=value`. `g3d` inside a termd terminal reaches that terminal's
  daemon through `G3D_TERMD_SOCKET` when given neither `--ns` nor `--socket`. The detach key also
  reads `G3D_DETACH_KEY`.
- **A client with no shell** (a GUI viewer's "new terminal", an agent manager, a service) sends no
  `argv` for a plain new terminal and **no `env_base`**: it is a creator with no shell, so its
  terminals get the desktop session's environment whatever started that client, and the default
  program is the passwd shell. It passes a `cwd` when it has one to offer (a project's root).

**Defaults applied** (the table's "change" and "new" rows): scrollback 10,000,000 bytes, clamp
64 MiB (`--scrollback`, `--max-scrollback`); the PTY input buffer 16 MiB (`--input-buffer`); the
lossy queue 4 MiB and the blocking owner's 1 MiB / 256 KiB marks, now settings (`--lossy-queue`,
`--block-high`, `--block-low`; `--block-low` must be below `--block-high`); the log rotated at
10 MiB keeping `.log.1` (`--log-max-bytes`, 0 = never): the holder renames it from its timer, the
brain, which shares the file, sees the path name another file before its next line and reopens it;
RFC 3339 lines with the role and pid, values printed as values (`ended: code 0`); the default
program, cwd, `TERM_PROGRAM`, locale fill and scrub as above. **Idle exit stays 300 s** ("keep"),
and status followers don't count toward it ([Status as built](#status-as-built-2026-11-12), with
the status interval and recent errors). The socket directory is found
from the uid (`g3d::paths::socket_dir`; a client in another language follows the same rule):
`/run/user/<uid>/g3d`, else `/tmp/g3d-<uid>`, ignoring `$XDG_RUNTIME_DIR` and `$TMPDIR`
(`tests/attach.rs` checks that `env -i` and a desktop environment find the same socket). The holder refuses a socket directory that is not a directory, is another
user's, or is writable by group or others (tmux's check of `/tmp/tmux-<uid>`). Process trees are
applied ([as built](#process-trees-and-the-holders-re-exec-as-built-2026-11-14)).

**The test hooks are compiled out** of every build but the tests': the cargo feature `test-hooks`
gates the magic `INPUT`s, the failing brain, the named engine and the user-manager stand-in, and
`cargo test` needs `--features g3d-termd/test-hooks` (each daemon test binary has a test that fails
saying so when it is missing, and the hook-driven tests are gated on it). `make`'s release
binary was checked to hold none of the hooks' strings.

**`make`** builds `g3d-termd` and `g3d` (release, no test hooks) and installs them into
`G3D_BIN_DIR`, copy then rename, so a running daemon keeps its inode. It fills `vendor/` first
(`crates/xtask`, from the per-user download cache; [Build and
vendoring](#build-and-vendoring)). A bare `cargo build` before any `make` (no `vendor/` yet)
fails inside libghostty-vt-sys's build script ("GHOSTTY_SOURCE_DIR does not contain
build.zig"), whose message we don't control; `.cargo/config.toml` says to run `make` (or
`make vendor`) once.

**Gates** (all on private sockets and a scratch `--config`, `--env-source daemon` unless the test is
about the source): `src/env.rs`'s unit tests (the composition: each layer winning over the one
before and tagging what it set; the scrub and `pass` exempting from it; the fill only where the
base lacks; the no-caller base from the source, else the daemon's start value per allowlisted name
only, and `pass`/`drop`; the name-by-name expansion launchd is asked with and its answer's parser;
`termd.toml` parsing and every error naming its line; `${VAR}` expansion; the config path; login.defs'
`ENV_PATH`; the shell choice and login argv0, `PATH` resolution, the locale rule, the request's and
the caller's checks and limits, cwd checks, busctl's JSON); `crates/g3d/src/env.rs`'s (what `g3d
new` sends and leaves out, `-e`, `g3d env`'s lines); `tests/env.rs`, a daemon started with `env_clear`
plus a stale `DISPLAY`, Terminal.app's and tmux's identity, a parent shell's `SHLVL`/`PWD`/`COLUMNS`,
`SIGINT` ignored and a soft fd limit of 1000: each program's `/proc` environ, argv[0], cwd,
`SigIgn`/`SigBlk` and limits against the policy, and `env`'s tags against environ; an empty caller
environment composing exactly the fill and termd's own; reserved and malformed names refused (in
`env`, and the size and name rules in `env_base`); a caller's odd environment (a stale `DISPLAY`, a
Rex tab's `REX_SESSION`, a custom `FOO`) arriving but its markers, and the same daemon's no-caller
terminal getting the session's fresh `DISPLAY`; a stripped creator (a service's case) getting the
session's handles and none of its other variables; the session source re-read at every create
through the stand-in (a changed `DISPLAY` reaches the next terminal, not the running one; a name it
lacks is the starter's; an unreadable one falls back to the start values, logged and warned);
`termd.toml`'s `pass`, `drop` and `set` reaching a terminal, a bad file failing creates naming its
line and the status saying so, a fixed one read again; and, when a user manager answers, the real
one beating the starter's `DISPLAY=:99` (read-only, into a terminal running `sleep`);
`crates/g3d/tests/attach.rs`, `g3d new` from a shell with that odd environment, with `-e`, then
`--clean`, and `g3d env`'s tags;
`tests/daemon.rs`, a daemonized namespace's log rotated at 4 KiB, with the brain's next line in the
new file.

## Status as built (2026-11-12)

What the code has of [Status](#status), and where it departs from it. Protocol 1.1 is whole: the
daemon announces `proto` `[1, 8]` (1.2 adds [keys and paste](#keys-and-paste-protocol-12), 1.3
`key`'s `option_as_alt`, 1.4 [the mouse](#the-mouse-protocol-14), 1.5 a paste of any size, 1.6
`ERROR` `exiting` and `daemon.exit_reason` when a namespace leaves, 1.7 `capture`'s `"grid"`, 1.8
[the set of terminals as events](#the-terminal-set-as-events-protocol-18)) and the feature `status`.

**The daemon** (`crates/g3d-termd/src/status.rs`, the types in `g3d-wire`'s `Status`):

- Owner threads publish into each terminal's `TermStats` as things change: input bytes, the last
  output time, queued input, the snapshot store's two blob sizes (read from the restored blobs'
  `fstat` at a brain start) and the `seq` the newest is at (`saved_seq`: where a crash now would
  bring the terminal back to), the `pwd`, the flow (`live`/`blocked`/`paused`), how it was restored,
  and every subscription's role, mode, flow, viewport and view offset, plus `last_writer` and paste
  state, before every reply (and after non-replying commands) so an off-owner `status` immediately
  following a reply sees the new state without a barrier. Queue depth, lag
  and the resync count (`SubShared.lags`) are atomics the tick reads live. History rows and
  `memory_usage` (primary + alternate resident and compressed bytes) are sampled on the owner's own
  loop once a second; that loop wakes at least every 500 ms anyway, so no owner thread is woken for
  status.
- One tokio task ticks: it samples every terminal's `seq` and input count into a window of
  `--status-rate-window-ms` (5,000), and when anyone follows, builds the document once, serializes
  it once (`Arc<[u8]>`) and queues it to each follower that is due. A follower is due at once after
  `status_follow`; then when the change key moved (the document hashed with `at`, RSS, memory,
  `snapshots.bytes`, subscribers' `queued` zeroed and each rate reduced to zero-or-not) or any
  terminal's `seq` or input count moved between two samples since its last push (not "any rate is
  non-zero", which held for a whole rate window after one byte: an `echo` cost 20 documents at
  250 ms), no sooner than its interval; and at the keepalive regardless.
  A follower whose previous document is still queued is skipped (dropped, not queued). With no
  followers the tick only samples, once per `--status-interval-ms`. A terminal created under this
  brain gets a zero sample at its `created_at`, so a burst before the first tick counts in its rate.
- The holder tells each brain, in `welcome` (hold protocol 2.1, an additive minor), `restarts`
  (brains replaced by crash, watchdog, upgrade) and `last_start` (`first`/`crash`/`watchdog`/
  `upgrade`, when, and the dead brain's exit). The brain adds what came back how and the unseen
  bytes, in total and per terminal (`terminals[].unseen`, beside `restored`). A brain started
  after the brain was failed also gets `last_start.failed_at` (when the holder marked it failed,
  carried until a brain is welcomed) and opens its errors with `brain_failed`, so the outage is on
  record once it is over. A crash or watchdog start opens the errors with `brain_crash`/`brain_watchdog`.
- RSS: `/proc/<pid>/statm` on Linux, `proc_pidinfo(PROC_PIDTASKINFO)` on macOS (`status::rss`, the
  cfg seam; `tests/status.rs` reads it for the holder and the brain on both); absent where it can't be measured.
- Recent errors: the last `--status-errors` (32) distinct `(code, terminal)`, newest first, from
  `spawn_failed`, `input_full`, `panic`, `lagged`, `restore`, `upgrade_failed`. **Departure:** the
  ring is the current brain's: a restart starts it over (with the reason for the restart). Keeping
  it across a crash would mean the holder storing it; nothing yet needs that. **Departure:**
  environment warnings ride `daemon.env.warnings` only (no UTF-8 locale; the session source
  unreachable, while it is; a bad `termd.toml`, while it is), not the errors; the source and the
  config file are probed once at brain start, off the async threads, so the document names them
  before the first terminal.
- Idle exit counts connections that do anything but `status`, `status_follow`,
  `status_unfollow` and `ping` (and since 1.8 `terminals_follow` and `terminals_unfollow`); a
  connection that follows and does nothing else is passive. Leaving (idle exit, `stop`,
  `SIGTERM`) first **stops accepting** (a connection made then waits in the backlog and sees the
  end, never a terminal created in a namespace about to go; `stop` did not do this before), then
  sends each follower a last document with `exiting: true` and no terminals and every other
  connection `ERROR` `exiting` (protocol 1.6: a bare close read like a crash, and a client rode
  out its whole reconnect window on it), closes them, and goes once each has that last frame in
  its socket, a second at most (it waited for the followers to close their own ends). Both say
  which way it left, in one of three words (`g3d_wire::exit_reason`: `stop`, `sigterm`, `idle`):
  the document as `daemon.exit_reason`, the `ERROR` in its message. A viewer shows "stopped" or
  "idle, gone" from the word instead of guessing from what it saw last; `g3d status` prints it
  (`exiting (idle)`).
- Leaving starts by refusing `create` (`busy`), under the lock a create holds while it runs
  (`Server::stop_creating`): `stop` and `SIGTERM` end every terminal before anything else, which
  takes as long as the slowest program takes to die, and a create from another connection in that
  time started a program the leaving then swept away, its subscribers given no `exit` (found
  reading `stop`; measured with a program that ignores `SIGHUP` and `--kill-term-after-ms` 1500:
  eight terminals created up to 1.4 s into a stop). The idle exit looks again with creates held
  off, and stays if a terminal was made since it looked.
- `stop` leaves as soon as it has replied. It used to sleep 200 ms between the reply and telling
  anyone else (measured: an idle connection's `ERROR` and a follower's last document 202 to 204 ms
  after the asker's reply, three runs). Ending the terminals was never the reason: that is done,
  and waited for, before the reply. The sleep came with the first daemon, whose `stop` called
  `exit` right after queueing its reply and needed the reply in the socket first; leaving has
  since waited for every connection's writer itself. `stop` now leaves from its own request
  handler, so the asker's connection is still among those waited for: the others hear 0.01 to
  0.3 ms after the reply (the same three runs). An asker that follows the status document hears
  the end the way a follower does, in its last document after its reply (it got the `ERROR` and
  no document).
- Settings (flags, passed to every brain): `--status-interval-ms` 1000, `--status-min-interval-ms`
  250, `--status-max-interval-ms` 60000, `--status-keepalive-ms` 30000,
  `--status-rate-window-ms` 5000, `--status-errors` 32.

**`g3d status [--json] [--follow [--interval MS]]`** (`crates/g3d/src/render.rs`): a header
(daemon, engine, namespace, uptime; holder and brain with RSS and restarts; environment, snapshot
store, connections, log), one row per terminal (id, program, size, subscribers, rate or idle time,
then what needs a look in yellow and the rest faint), the errors. Colour only on a tty and never
with `NO_COLOR` set (the no-color.org convention). `--follow` redraws in place on a tty (home,
draw, clear to end: no flash), appends when piped, rides an engine restart by the client rule and
ends when the namespace leaves; `--json --follow` is one document per line.

**Gates:** `crates/g3d-termd/tests/status.rs` (the shape against `tests/fixtures/status-shape.json`,
keys and types; throttling: the first push at once, a clamped interval, quiet between keepalives, a
change within the interval, every interval and never sooner while output flows, a rate crossing
zero, then quiet; a status-only follower doesn't hold an idle daemon and hears it leave; `stop`'s
last document; a crash and an upgrade counted in the next brain's document); `g3d-wire`'s test that
PROTOCOL.md's example document is a `Status` field for field; `g3d`'s render unit test.

## Process trees and the holder's re-exec as built (2026-11-14)

What the code has of [Process trees](#process-trees) and [Upgrading the
holder](#versions-between-holder-and-brain), and where it departs from them.

**Process trees** (`crates/g3d-hold/src/tree.rs`, `crates/g3d-termd/src/service.rs`):

- `g3d-termd --daemon` on Linux runs `systemd-run --user --collect --unit
  g3d-termd-<ns>-<pid>.service` (a socket namespace: `g3d-termd-sock-<hash>-<pid>.service`) with
  `Type=exec`, `Delegate=yes`, `KillMode=control-group`, `SendSIGHUP=yes`, `TimeoutStopSec=`
  `--kill-grace`, the log as `StandardOutput=`/`StandardError=append:<log>` (created `0600` first)
  and a fail-closed allowlist of starter environment variables (`--setenv=NAME`, C-B4): minimal
  daemon runtime controls (`HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANGUAGE`, `TZ`,
  `XDG_{CONFIG,DATA,CACHE,STATE}_HOME`, `G3D_TERMD_{DIR,ENV_SOURCE,CONFIG}`, `RUST_LOG`,
  `RUST_BACKTRACE`; plus `G3D_TERMD_TEST_*` only under `test-hooks`) and the configured no-caller
  session allowlist (`env::SESSION` plus `termd.toml`'s `[env] pass`, minus `[env] drop`), always
  excluding `env::SCRUB` and sensitive credential names (`*_TOKEN`, `*_SECRET`, `*_API_KEY`,
  `*_PASSWORD`, `*_COOKIE`, `*_CSRF*`) so caller harness, test-runner, and secret variables are
  never baked into transient unit files. It then exits 0 once the manager has started the unit, as
  the double fork's first parent did. The service
  runs `g3d-termd <the same flags> --systemd-unit <unit>`; the holder checks that `/proc/self/cgroup`
  is that unit's (only then is the subtree delegated to it, not merely writable: everything under
  `user@<uid>.service` is the user's to write, Ghostty's surface scopes included), moves itself into
  the leaf `holder`, and logs the mode. No `systemd-run`, a manager that refuses or doesn't answer
  within `--service-start-timeout-ms` (3,000): the double fork, saying why on stderr (its starter
  keeps it). `--cgroups off` skips the service. `busctl`'s bus finding applies (`XDG_RUNTIME_DIR` from the
  uid), so `env -i` starters get a service too.
- Each terminal's leaf is `term-<handle>`, made by the holder before the fork and joined by the
  child itself (`spawn::enter_cgroup`: `open`, `write("0")`, `close` on `cgroup.procs`, async-signal-
  safe) before `setsid`: no race with the program's first fork, no D-Bus call per terminal (the
  per-terminal transient scope Ghostty and tmux use needs a `StartTransientUnit` call and a wait
  for its job, which Ghostty does by polling its own cgroup for 250 ms). A failure to join fails the
  spawn (`spawn_failed`, "joining its cgroup"). Brains get `brain-<n>`. Leaves are removed when they
  empty.
- Session mode (no service, macOS): the tree is the session; on Linux the holder is the
  terminals' subreaper (`PR_SET_CHILD_SUBREAPER`), so an orphan's end is a reap the holder sees.
  The scan: `/proc/*/stat` (one pass for every tree a status document asks about); macOS
  `proc_listallpids` + `getsid` + `proc_pidinfo(PROC_PIDTBSDINFO)` (zombies left out, by
  `pbi_status`).
- The close rule (`Holder::close`, `advance_closings`): walk the tree first (so the report names
  what the first signal ended), read `tcgetpgrp`, then deliver `kill`'s signal once per process —
  one `kill(-fg)` to the PTY's foreground group plus per-PID signals only for walked members not in
  `fg` both before and after `kill(-fg)` (skipping `ESRCH`, falling back to per-PID on other
  `getpgid` errors); the holder keeps its copy of the PTY master until the program is reaped;
  `SIGTERM` to what is left at `--kill-term-after-ms` (0; skipped when the asked signal was already
  `SIGTERM`, which starts at stage 1); each followed by `SIGCONT`, so a stopped process acts on it
  (systemd's kill sends `SIGCONT` after its `SIGTERM`, systemd.kill(5); the kernel's hangup after
  its `SIGHUP`); `SIGKILL` at `--kill-grace` (`cgroup.kill` for a leaf). Done when the
  tree is empty: a leaf's `cgroup.events` (inotify, `IN_MODIFY`) or, for a session, a reap or a
  step finding none; a session's `SIGKILL` step ends it. The report (`killed`) goes to the log
  (`terminal t1 closed: SIGHUP → 3918499 sleep, …; SIGTERM → …; SIGKILL → …`), to the status
  document's `closes` (the last `--status-closes`, 16) and, when `SIGKILL` was needed, to the errors
  (`killed`). The brain's `kill` reply still comes when the program has ended; the tree's end is the
  holder's from then on.
- Leftovers: a program that exits on its own while its tree still holds processes leaves them
  running (logged, `leftover` to the brain, `daemon.leftovers` with what they are) until they end
  (`leftover_gone`: a leaf's `cgroup.events`; in session mode a reap on Linux, the holder being
  the subreaper, and on macOS, which has none, kqueue's `NOTE_EXIT` on each member,
  `tree::ExitWatch`, re-armed at every scan) or the namespace does. A namespace that holds
  leftovers is not idle: `--idle-exit` counts from when the last one ends.
- The holder's death: systemd stops the service when its main process dies and ends what is left
  of the cgroup (`SIGTERM` + `SIGHUP`, `SIGKILL` after `TimeoutStopSec`); measured: a holder
  `SIGKILL`ed with a terminal running `trap '' HUP TERM` and a `setsid`'d child doing the same left
  nothing, and the unit was collected. The brain, which sees the hold link close, runs the close rule
  on every tree it knows (the live terminals' and the leftovers') before it exits, waiting on pidfds
  (macOS: kqueue `NOTE_EXIT`) up to `--kill-grace`: in session mode it is the only one that does.
- **Departure:** each terminal is a leaf of the namespace's one delegated service, not its own
  systemd unit: `systemctl --user status g3d-termd-…` shows the holder, the brains and every
  terminal's tree as one unit's cgroup, and systemd-oomd sees one unit. **Departure:** the holder and
  the brain share the service (the design had a scope each): the holder's death ending the trees is
  the service's own lifetime, which separate scopes don't give.

**The holder's re-exec** (`g3d upgrade --holder`; `crates/g3d-hold/src/record.rs`,
`crates/g3d-termd/src/recheck.rs`, `Holder::run_check`, `exec_holder`, `resume`):

- The brain's `upgrade` with `holder: true` runs its usual handoff; the holder plays the candidate:
  it writes a **trial record** of itself and runs the new binary as `g3d-termd <its flags>
  --check-holder-record <fd>` (the record's fds' close-on-exec cleared in that child only; its
  stdout and stderr on a pipe the poll loop reads, its exit a reap), which answers one JSON line
  with its version and engine. Then the brain cuts (snapshots when the engine matches, else VT
  repaints), the holder writes the **final record** (every handoff blob in its store) and runs the
  check again, which now also reads each live terminal's newest blob as the new brain will (the
  handoff flag, its id, exact at the terminal's mark, its engine). Only then `commit`: the old brain
  closes its connections with `ERROR restart` and exits; the holder writes the record once more
  (what ended meanwhile), clears close-on-exec on what it names and `execv`s `g3d-termd <its flags>
  --holder-resume <fd>`. The new image takes the record (the same pid, lock, listener, page,
  masters, store, closes in progress and leftovers; the first holder's soft `RLIMIT_NOFILE`;
  `instance` and `started_at`), reaps what ended across the exec (its `SIGCHLD` was discarded with
  the old handlers, its zombie wasn't), and starts a brain of its binary (`last_start` `upgrade`),
  which restores every terminal exact. Connections flush event-driven after `commit` (closing
  our side once `ERROR restart` is written and `SHUT_WR` sent, without waiting for idle peers to
  close), and the holder's fds stay flat aside from the new handoff blobs.
- Anything before the commit that fails (the check refuses, exits, hangs past
  `--upgrade-deadline`, the binary isn't one) aborts as a brain upgrade's failure does: the brain
  resumes, no connection drops (`upgrade_failed` to the asker, naming the check's answer). After the
  commit only the `execv` can fail: the holder puts the fds' flags back and starts a brain of its own
  binary from the handoff (every terminal exact); that brain's errors carry `upgrade_failed` and `g3d
  upgrade --holder` reports it.
- `SIGTERM` to the holder ends the namespace at any stage of an upgrade. Before the commit it aborts
  the upgrade first (the brain resumes, then hears `shutdown` and ends its terminals); after it, the
  holder ends the namespace as soon as the old brain has gone, with no re-exec and no candidate (its
  socket and lock are already given up). The re-exec runs once every signal already read is handled:
  it blocks `SIGCHLD`, `SIGHUP` and `SIGTERM` and drains the self-pipe; a `SIGTERM` there ends the
  namespace instead, any other is raised again and stays pending, blocked, across `execve` (POSIX
  keeps a process's signal mask and pending signals across `exec`), for the new image, which
  unblocks them once its handlers are in. `g3d upgrade --holder` meeting nothing at the socket says
  the namespace ended and fails.
- The record (`G3DHREC1`, format 1.0; `tests/fixtures/holder-record-v1.bin`) is frozen like the
  blob: a major the reader doesn't know is refused at the check, a minor only adds fields.
- `daemon.holder.upgrades` counts holder re-execs (both `g3d upgrade --holder` and `--rescue`);
  `g3d upgrade --holder [--binary PATH]` prints the holder's new version, or why it didn't re-exec.
  A holder from before hold 2.2 has no re-exec and answers `holder: true` with `unsupported` (it
  takes `g3d stop` once).
- **Rescue re-exec without a brain (`SIGUSR1`, `g3d upgrade --holder --rescue`).** A holder that
  cannot start or welcome a brain (failed, or wedged in a restart loop before its brain ever sends
  `alive`) must still be upgradeable in place without losing its terminals. The holder installs and
  unblocks `SIGUSR1` (alongside `SIGCHLD`, `SIGHUP`, `SIGTERM`) in both `run()` and `resume()`, so
  a blocked mask inherited from its starter cannot disable rescue; across `execv` `SIGUSR1` is
  blocked, `reexec` drops any `SIGUSR1` already in the self-pipe, and `resume` sets `SIGUSR1` to
  `SIG_IGN` before installing handlers so a duplicate that arrived while blocked across `execv` is
  discarded rather than triggering a second rescue:
  - before acting on `SIGUSR1`, the holder drains any pending messages on the brain's link
    (`read_peer`) so an `alive`, `upgrade`, or `exit_namespace` already waiting in the socket
    buffer counts;
  - purely event-driven (zero grace timers): while `watchdog_kills == 0`, it strictly refuses a
    serving brain (`alive` seen: logs and points at `g3d upgrade --holder`), an active upgrade or
    ending namespace, or a first starting brain (`unserved_failures == 0`: refuses so a healthy
    slow restore is never killed; if that brain is actually wedged, the watchdog ends it, after
    which rescue acts — or with the watchdog off, the log names the brain's pid to kill by hand).
    Watchdog kills increment `watchdog_kills` **only** when the dead brain never served a full
    clean watchdog period (`served_since` is `None` or no non-aborted `alive` arrived at
    `>= served_since + watchdog`), and `watchdog_kills` clears once a brain serves cleanly longer
    than `watchdog`: an alive-then-wedge loop stays rescuable, while a one-off watchdog kill of a
    long-serving brain does not let rescue kill the next healthy slow-restoring brain;
  - when no brain runs (`brain.is_none()`), when an unserving brain is preceded by at least one
    unserved failure (`unserved_failures > 0`), or while `watchdog_kills > 0`, the holder kills and
    reaps any running brain first (counting it under `restarts.crash`), runs the existing trial
    `--check-holder-record` against the binary on disk (`self.exe`, bounded by the existing
    `--upgrade-deadline`, and validating every `Trees`/`Tree` entry `resume()` parses), and on pass
    re-execs via `exec_holder` (`handoff: false`, incrementing `daemon.holder.upgrades`) so every
    shell stays alive and the new brain starts with `last_start.reason: "crash"` (opening
    `brain_crash` and restoring from the stored crash snapshots);
  - if the trial check fails or times out, or if `execv` fails after the check passed, rescue aborts
    loudly, rolls back fds/counters, and keeps every terminal alive;
  - advertisement: `<socket>.lock` stays strictly `<pid>\n` (held with `flock`) for older clients
    and scripts. Once its signal handlers are installed and unblocked, the holder takes a single
    non-blocking exclusive `fcntl` write lock (`F_OFD_SETLK` on Linux, `F_SETLK` on macOS — zero
    retry, zero sleep; if unavailable it logs and skips advertising) on a sibling file
    `<socket>.holder` (mode `0600`, always `FD_CLOEXEC` so the lock drops atomically on `execv`
    into an older binary, never re-opened by the holder so macOS's per-process close rule cannot
    release it, re-stamped via `utimes(2)` on the existing hourly `restamped` pass alongside `.sock`
    and `.lock`, unlinked on `leave_path`) carrying JSON `{pid, instance, rescue: "USR1", version,
    upgrades}`. Even if a `SIGUSR1` arrives mid-exec into an older binary, `SIGUSR1` stays blocked
    across `execv` and an older binary only unblocks its own three signals;
  - client safety: `g3d upgrade --holder --rescue` uses `Client::probe` with strict parent checking
    (even a bare relative `--socket` must live in a `0700` directory owned by this uid, while
    normal client commands keep their existing bare-relative behaviour), opening the socket parent
    by fd (`O_DIRECTORY | O_NOFOLLOW` + `fstat`) and using a non-blocking `AF_UNIX` connect bounded
    by the 10 s deadline so a full listener backlog cannot hang forever. Note that `probe` connects
    by path after verifying the directory by fd (not exploitable because `signal_holder_rescue`
    re-verifies the directory by fd via `openat` and pins the holder via `pidfd` on Linux before
    signaling), and on macOS a full `AF_UNIX` listener backlog typically returns `ECONNREFUSED`
    (read as `NotRunning` — a false refusal in the safe direction). It proceeds to signal **only**
    on `Probe::BrainFailed` from a verified peer or `Probe::Unanswered` (full backlog on a verified
    dir, or handshake timeout after `verify_peer_uid`), dying immediately on unsafe directories,
    symlinks, peer UID mismatches, or protocol errors. `check_holder_rescue` opens the verified
    directory fd itself, opens `.lock` and `.holder` via `openat(..., O_NOFOLLOW)`, checks `.lock`'s
    `flock`, and queries `.holder` read-only with `F_OFD_GETLK` (Linux; `l_pid == -1`, matched to
    `.lock` via JSON pid inside the `0700` dir) or `F_GETLK` (macOS; verifies
    `l_type == F_WRLCK && l_pid == lock_pid`) without taking any lock on `.holder`, so an older
    holder (where `SIGUSR1` defaults to terminate) is never signaled and clients never contend with
    the holder. On Linux, `signal_holder_rescue` opens `pidfd_open(2)`, re-verifies the directory
    and both locks while the pidfd pins that process identity, and delivers `SIGUSR1` via
    `pidfd_send_signal(2)`, closing the check-to-kill PID-reuse window completely (on macOS, which
    lacks pidfd, the tiny check-to-kill window before `kill(2)` is accepted). Plain `g3d upgrade
    --holder` probes up to 15 s (non-blocking connect + handshake) and names `--rescue` on
    `BrainFailed` or `Unanswered` when the holder advertises it.

**Gates:** `tests/trees.rs` (cgroup mode under the user manager, read-only otherwise: a close ends
a tree whose program and children ignore `SIGHUP` and `SIGTERM`, one of them `setsid`'d away, with
the close's three steps reported and a `killed` error; the holder `SIGKILL`ed with the same tree
running leaves none of it; `stop` ends the trees and a `nohup` job an ended terminal left, which the
status listed; session mode: a close and `stop` end a session whose job has its own process group,
and the holder's `SIGKILL` leaves nothing of it, ended by the brain); `tests/holder.rs` (a holder
upgrade under a 300,000-line flood: no byte lost, both terminals exact, the shells' pids, parent
and tty unchanged and a `SIGHUP` trap never firing, the holder's pid the same; candidates that exit
or hang leave the holder, brain and connection serving; a candidate reading only the next record
major is refused, naming both formats; six upgrades with the holder's fds and RSS flat; in a
systemd service, the holder back in its leaf and a terminal's tree, `setsid`'d member included,
kept and ended by a close after; `SIGTERM` in the commit's drain ends the namespace with no
re-exec, and in the final record's check aborts the upgrade and ends it at once); `trees.rs`
also: a close's report names the program its first signal ended, a stopped process is continued
and ends at `SIGHUP` with no `SIGKILL`, and a leftover keeps an idle namespace until it ends;
`g3d-hold`'s units (the record round-trips, a torn, short or
foreign one is refused, every fixture decodes; `/proc` names with parentheses; this process found
in its session); `crates/g3d/tests/attach.rs` (`g3d attach` and `watch` ride `upgrade --holder`).
Every one of these fails on the code before it (checked: the old daemon left the trapped processes
running, and answered `holder: true` with `unsupported`).

## Measured ground (2026-11-12)

Each line was checked on the build machine against libghostty-vt 1.0.1 (Ghostty tag
`vt-1.0.1`, commit `108cacb1`) through libghostty-rs at rev `cd4d497e` (its "vt-sys:
update to vt-1.0.1" commit), built with Zig 0.17.0 and Rust 1.98.1.

| Question | Answer | Evidence |
|---|---|---|
| Does it build here, offline? | Yes. The release source tarball plus the `-deps` tarball, passed as `GHOSTTY_SOURCE_DIR` / `GHOSTTY_ZIG_SYSTEM_DIR`, build with no network fetch. About 90 s cold. | Probe crate built and ran. Zig 0.17.0 (ziglang.org SHA-256 and minisign verified); both libghostty tarballs and `SHA256SUMS` minisign-verified against the key in `PACKAGING-LIBGHOSTTY.md`. |
| Is a `Terminal` thread-safe? | No, and the bindings enforce it. Upstream: "calls on one handle are never thread-safe. But calls across multiple handles are." `Terminal` and `RenderState` are `!Send + !Sync`. | `dist/doxygen/pages/conventions.md` "Threads"; a `fn need_send::<Terminal>()` probe fails to compile (raw `NonNull<TerminalImpl>` and `*mut VTable`). |
| Can the formatter emit a VT repaint? | Yes. VT format with every extra except the palette, restricted by a selection to the active area, replayed into a fresh terminal gives an identical active area, cursor and modes (bracketed paste survived). It includes `CSI ? 1049 h` and the alternate screen's contents when a TUI is up. | Probe: 100k scrolled lines, active-area repaint 1,368 B built in 8 µs, replay equal. Without a selection it emits all scrollback too (145 KB in 0.7 ms for 2,567 rows). |
| What doesn't the repaint carry? | The title (termd appends OSC 2 itself); the primary screen while the alternate is shown (the viewer has a blank primary after `?1049l`); unfinished input. | Probe: replayed title empty; after `?1049l` the viewer's row 0 is empty, termd's is `PRIMARY TEXT`. |
| Is a repaint safe mid-escape-sequence? | Yes, with the continuation API: enable `set_continuation_max_bytes`, append `continuation_write` output to the repaint. | Probe: a cut after `ESC [ 3` replays equal with the continuation and prints `1mRED` without it. |
| Palette noise | `Extras::ALL` emits all 256 palette entries (5,522 B) even when unchanged, and would override a viewer's own theme. Emit only entries that differ from the default (zmx does the same). | Probe. |
| What does `snapshot.h` carry? | Everything: both screens with pages, cursor and saved cursor, charsets, Kitty keyboard stack, all three mode sets (current, saved, default), palette and overrides, title, pwd, scrolling region, tab stops, Kitty images, and the parser's unfinished input. Ordered so the screen is usable before history arrives. The byte format is outside the ABI promise ("format version 1 is a work in progress"). | `dist/doxygen/pages/guides/snapshots.md`, `src/terminal/snapshot/terminal.zig`; probe: a 3,961 B snapshot restored alt screen, cursor, title and bracketed paste. |
| Does the static lib need a C++ runtime? | No. simdutf's and Highway's C++ symbols resolve inside `libghostty-vt.a`, which defines its own `__cxa_pure_virtual` stub. The probe binary links only `libc` and `libgcc_s` (Rust's unwinder). | `nm -u` on the 22 MB archive, `ldd` on the probe. |
| Default scrollback | 10,000 bytes, rounded up to one page (about 400 KB). The 10 MB the prototype saw was ghostty-web's wasm build. termd sets it explicitly anyway. | `scrollback_max_bytes()` on a new terminal = `Some(10000)`; the Rust doc says the same. |
| Are DA/DSR answered? | Yes, through `on_pty_write`: DA1 `ESC[?62;22c`, CPR `ESC[2;6R`, DA2, XTVERSION (`libghostty`), DECRQM. OSC 10/11 are answered **only** once default colours are set, and `CSI 18 t` only with an `on_size` handler. | Probe. |
| Dirty rows | `RenderState::update` + `next_dirty`: a fresh terminal reports Full/24 rows, a 2-line write Partial/2, one character Partial/1, a resize Full/30. | Probe (for a packed-cells encoder). |
| cargo-zigbuild with Zig 0.17 | Works. cargo-zigbuild 0.24.1 + Zig 0.17.0 builds `aarch64-unknown-linux-musl` through its zig-cc wrapper, including a C dependency; both run under qemu-aarch64. `aarch64-unknown-linux-gnu` was not tried (its rustup target isn't installed here), nor libghostty itself for arm64. | Probe. |
| Snapshot cost (for crash restore) | 120×40, full 2 MiB history: 489 KB in 0.3 ms, decode 0.5 ms; full 10 MB history: 2.6 MB in 1.4 ms (16 MiB: 4.5 MB, 1.6 ms encode, 5 ms decode); an idle prompt: 1.2 KB in 8 µs. LZ4 on build-log text: 37 KB / 205 KB / 349 KB | Probe (`encode_snapshot_alloc`), single runs; `lz4 -1` on the encoded bytes |
| Rows per scrollback cap, and idle compression | 120 columns of build-log text: 2 MiB ≈ 1,600 rows, 10 MB ≈ 9,300, 16 MiB ≈ 15,800. `compress(Full)` takes 10 MB resident to 0.86 MB in 1.4 ms | Probe (`memory_usage`) |
| PTY output buffered with no reader | 13,824 bytes, then the writer blocks | Python `pty.openpty`, raw mode, non-blocking writes |
| `IUTF8` on a new PTY | off (Linux) | Python `termios` on `pty.openpty` |
| Parse speed, native | 100,000 coloured lines (about 5 MB) through `vt_write` in 10.6 ms. The ghostty wasm build measured 69–80 MB/s in the prototype. | Probe (single run). |

## Prior art taken, and not

- **phux** (Rust, libghostty-rs, the closest relative). Taken:
  - the `!Send` terminal owned by one task;
  - a bootstrap profile that is "synthesized VT, then raw PTY bytes", cut at an inclusive `base_seq` (our `seq`);
  - structured key input encoded server-side, for the clients that have keys but no terminal (a GUI viewer; [Keys and paste](#keys-and-paste-protocol-12)), beside raw bytes for the ones that have one;
  - the server answering each terminal query once while clients suppress replica replies;
  - versioning where only a major refuses, minors add fields that old peers skip and features are announced;
  - fence-and-recut instead of an unbounded backlog for a lagging consumer.

  Its hot upgrade (hand the listening socket and PTY fds to the new image, a frozen upgrade blob the candidate parses first) shapes `g3d upgrade` ([Holder and brain](#holder-and-brain)). Not taken:
  - its "smallest view wins" size rule;
  - a single current-thread runtime for every terminal (a flood in one would stall the rest; the prototype's load was 14 terminals flooding at once).
- **zmx** (Zig, one daemon per session, libghostty). Taken:
  - keep synchronized output (2026) off in a repaint (termd also clears it in the preamble
    with `CSI ? 2026 l`, so a viewer cut inside a sync frame recovers);
  - restore colour overrides, not the whole palette;
  - print scrollback before clearing and repainting the screen, so it lands in the viewer's own scrollback (`history_rows`);
  - a capture verb with a row count;
  - a fixed header carrying a protocol version.

  Lesson taken the other way: zmx's `Info` record is a frozen C struct that "breaks `zmx list` against running daemons" if it grows. Our control payloads are JSON objects that grow by adding fields. zmx's leader is "the last client to type" and it filters terminal replies out of non-leader input heuristically. Ours is explicit (`own` / `take`), and query answering is termd's alone.
- **gomuxai's (now rmuxai's) Mechanism B** (own the PTY, fan out). Taken: the daemon sees every byte before the PTY, so input provenance (which connection, which role) and any future arbitration live in one place. Its warning stands: we reimplement the boring part of tmux (resize, signals, the alternate screen), so S1's gates aim at those.
- **tmux**. Its first client's long fight with it (copy-mode traps, `refresh-client` hitting the wrong client, lines dropped under load, `?1049h` pinned for the whole session) is why termd exists. One behaviour is kept on purpose: scrolling back is per viewer and freezes that viewer's output, as copy-mode did. That is `view`.

## Process model

### One daemon per namespace

A namespace is a name (`default`, a test's random name). Its socket is
`/run/user/<uid>/g3d/termd-<ns>.sock` when logind's runtime directory `/run/user/<uid>` exists
and is the user's alone (owned, `0700`). Otherwise (always on macOS; on Linux without logind, as in
some containers) it is `/tmp/g3d-<uid>/termd-<ns>.sock`, tmux's rule (`/tmp/tmux-<uid>`). Both are
found **from the uid, never from the environment**: not `$XDG_RUNTIME_DIR`, which a client or
daemon started from `env -i`, cron or a service manager doesn't have, so it would serve
`default` at `/tmp/g3d-<uid>` while the desktop's `g3d` looks in `/run/user/<uid>/g3d` (two
`default` daemons, and a service's terminals invisible from the desktop; found by the verifier).
`$G3D_TERMD_DIR` is the one override, an explicit choice like tmux's `TMUX_TMPDIR`. Known limit:
a daemon started before the user's first login on a host without lingering (no
`/run/user/<uid>` yet) serves from `/tmp/g3d-<uid>`, and a later desktop client looks in
`/run/user/<uid>/g3d`. It ignores `$TMPDIR` on purpose: with `$TMPDIR` unset, Rust's `temp_dir()`
answers macOS's per-user `/var/folders/…/T/` while Go's `os.TempDir()` answers `/tmp`, so a Go
client and the daemon it started would look in different places (measured on an Apple Silicon Mac); and macOS's
`$TMPDIR` is 49 bytes, which leaves too little of `sun_path`'s 104 for a 64-byte namespace (zellij
carries a hard-coded guard for the same reason). `g3d-termd --ns <name>` or `--socket <path>`
picks it.

Every directory the daemon serves from (`$G3D_TERMD_DIR`, `/run/user/<uid>/g3d`, `/tmp/g3d-<uid>`)
is created `0700` and refused, loudly, when it is not a directory, is owned by another user, or is
writable by group or others (tmux's check). Because `/tmp` is cleaned (macOS's `tmp_cleaner` deletes
regular files untouched for 3 days, systemd-tmpfiles' `/tmp` rule after 10), the holder re-stamps
its socket and lock with `utimes` every hour: a deleted lock would let a second daemon take the
namespace and unlink the live one's socket.

A client picks a namespace (`g3d --ns <name>`), so two clients on two namespaces can neither
see nor kill each other's terminals. Tests always pass `--socket` (or `G3D_TERMD_DIR`) with a
path in their own scratch directory, never a namespace someone might use.

Single instance: the holder holds an exclusive `flock` on `<socket>.lock` for its whole
life. Only the lock holder may unlink a stale socket file and bind. A second daemon on
the same namespace fails at the lock and exits non-zero, naming the holder's pid.

### Who starts it

The client that first needs it. To create a terminal, a client connects to the namespace's
socket. If nothing listens, it starts `g3d-termd --ns <ns> --daemon`, then retries the
connection with backoff for up to 3 s, and fails loud with the daemon log's tail if the daemon
still isn't up (`g3d::start`, which `g3d new` uses). Before spawning `--daemon`, `g3d::start`
(`connect_or_start` and `start_daemon_only`) validates the namespace name and socket path length
(`<= g3d_wire::MAX_SOCKET_PATH_BYTES`), strips caller session and relay controls
(`G3D_TERMD_SOCKET`, `G3D_TERMD_ID`, `G3D_RELAY_*`) from the child environment, and fills a
minimal `PATH=/usr/bin:/bin:/usr/sbin:/sbin` if `PATH` is unset or empty. Listing starts nothing:
a namespace with no daemon has no live terminals.

`--daemon` detaches properly. On Linux with a systemd user manager (`--cgroups auto`, the
default), the namespace becomes a transient user service: `systemd-run --user` starts the holder as
the service's main process with a delegated cgroup, the log as its stdout and stderr, and only the
fail-closed allowlisted subset of the starter's environment (minimal daemon runtime controls plus
`env::SESSION` and `termd.toml`'s `[env] pass` minus `[env] drop`, always excluding `env::SCRUB`
and sensitive credential names; C-B4), and `--daemon` returns once the manager has started it. A per-user daemon
that owns processes normally runs under the service manager (shpool ships a user unit; Ghostty
itself runs as `app-com.mitchellh.ghostty.service` and puts each surface in a scope), and it is what
gives termd [process trees](#process-trees) and a holder whose death ends them. With no manager, or
one that doesn't start the unit within `--service-start-timeout-ms` (3 s), and on macOS, it is the
classic double fork:

1. fork; the parent waits only for the child's exit status;
2. `setsid` (a new session, no controlling terminal);
3. fork again and exit the middle process, so the daemon can never reacquire a terminal
   and is reparented to init (or the subreaper);
4. `chdir("/")`, `umask(077)`, stdin from `/dev/null`, stdout and stderr to the log
   (`$XDG_STATE_HOME/g3d/termd-<ns>.log`, else `$HOME/.local/state/...`), close other fds.

A client that starts it must **never** set `PR_SET_PDEATHSIG` on it or put it in a
kill-on-exit set: outliving its starter is the point. Nor does it wait on it (the service
manager, or the double fork, means there is nothing to wait for). An operator can also start it
by hand.

`g3d` locates `g3d-termd` (`g3d::start::find_termd`) in this order, requiring an executable file:
`$G3D_TERMD_BIN` when set non-empty (overrides every other location and is a hard error with no
fallback if missing or not executable), beside its own executable (`<exe_dir>/g3d-termd`), on
`$PATH`, in `~/.local/bin/g3d-termd` and `~/.cargo/bin/g3d-termd`, and finally in standard system
and package-manager bin prefixes omitted from minimal GUI or non-login SSH `PATH`s — failing loud
naming every place it looked.

### Lifetime

- **Idle exit.** When the namespace has no terminals and the brain has had no connections for
  `idle_exit` (default 300 s; 0 = never), the holder removes the socket and exits, and the brain
  with it. The name goes first: as the namespace starts leaving (idle exit, `stop`, `SIGTERM`)
  the holder removes the socket and releases the lock at once, before the followers' farewell,
  the shells' hangup grace and the brain's exit, so a client finds nothing (`ENOENT`) and may start
  a new daemon on the name right away (it used to meet, for about a second, a socket that accepted,
  hung and reset, and a start that failed with "another g3d-termd serves"). A connection that only follows status (or pings) does not count: a viewer may keep a
  status connection to every namespace it shows ([Status](#status)), and an empty daemon must
  still be able to leave. Followers get a last `status` event with `daemon.exiting: true` and
  `daemon.exit_reason` (`stop`, `sigterm` or `idle`), then
  the close; any other connection open when a namespace leaves (`stop`, `SIGTERM`) gets `ERROR`
  `exiting`, so it knows not to reconnect. The next client that creates a terminal starts a fresh namespace. An empty daemon exiting is also the
  natural point where a new binary takes over.
- **A child exits.** The holder reaps it and tells the brain its status. The brain reads the PTY to
  EOF (so no output is lost), sends `exit` + `closed` to every subscriber, and releases the
  terminal.
- **The brain crashes, or is upgraded.** The shells keep running. See [Holder and
  brain](#holder-and-brain).
- **The holder dies.** Every PTY hangs up, and every terminal's whole tree is ended: by the service
  manager (the holder is its service's main process) and by the brain, which outlives it by a
  moment. See [If the holder dies](#if-the-holder-dies).

## Holder and brain

Until S1, one process held the PTYs and ran everything else, so a crash or an upgrade of termd
ended every shell. termd is now two processes per namespace:

```
            g3d-termd  (the HOLDER: one per namespace, the shells' parent)
            ┌──────────────────────────────────────────────────────────────┐
            │ <socket>.lock (flock) and the listening socket (re-stamped)  │
            │ per terminal: the PTY master fd, pid, argv, exit status      │
            │ the store: snapshot and handoff fds (FDSTORE-style, named)   │
            │ supervises the brain: start, restart, backoff, watchdog      │
            └───────┬─────────────────────────────────┬────────────────────┘
      fork + exec   │   socketpair: the hold protocol │  fork + exec
      each program  │   (frames + SCM_RIGHTS)         │  the brain
            ▼       │                                 ▼
     shells, each   └────────────────────▶ g3d-termd --brain  (the BRAIN)
     on its own PTY                        libghostty, the owner threads, the
                                           public protocol, clients, status
```

- The **holder** is the shells' parent and keeps a copy of every PTY master fd. It is small and
  changes rarely: no libghostty, no tokio, one thread, a `poll` loop. It does not read the PTYs.
- The **brain** is everything else: one libghostty `Terminal` per terminal on its owner thread,
  the public protocol, the clients, the status stream, the environment policy. It reads and writes
  its own copy of each master fd. It can crash, be killed, or be replaced, and no shell notices.
- The brain gets its fds from the holder over `SCM_RIGHTS`: the listening socket, every PTY master,
  and the stored snapshots and handoff record.

Both run from the one `g3d-termd` binary: `g3d-termd --ns <ns>` is the holder, which starts
`g3d-termd --brain` itself (the brain is never started by hand). The holder's code is its own crate,
`g3d-hold`, which depends on `rustix`, `libc`, `g3d-wire` (the frame codec) and `serde_json` and
nothing else, so Cargo itself keeps libghostty and tokio out of the holder. On Linux
the processes name themselves `g3d-termd` and `g3d-termd-brain` (`PR_SET_NAME`), so `ps` and the
status window tell them apart.

### What others do

| Tool | Who holds the PTY | What a crash or upgrade does | Taken / not |
|---|---|---|---|
| **tmux** | one server process holds every pane's PTY, grid and history | `kill-server`, a crash or an upgrade ends every pane. A new client against an older server refuses with a protocol version mismatch, so people keep the old binary running until their sessions end. One process keeps tmux simple: one event loop, one shared state, no cross-process consistency | Not taken: the single process is what this split removes |
| **dtach**, **abduco** | one tiny master process per session holds the PTY and serves attaches; no screen state | the master never upgrades; a reattach gets no screen, only a redraw nudge (dtach `-r none\|ctrl_l\|winch`, default `ctrl_l`) | Taken: the holder is dtach's master minus the serving; the redraw nudge after a crash (`winch`) |
| **zmx** | one daemon per session holds the PTY and a libghostty-vt beside the stream | the session's daemon is the session; restore on reattach is a libghostty snapshot | Taken: the snapshot as the way a screen comes back |
| **shpool** | one daemon holds every shell in a table, with an in-memory `shpool_vt100` render | shells are the daemon's children, so a daemon restart ends them; ships a systemd user service and socket | Taken: restore modes (`screen` = redraw from the render; `simple` = only `SIGWINCH`) |
| **hexe** | a `pod` process per pane owns the PTY and a 4 MiB raw byte ring; `ses` is the session authority | "SES can crash and be restarted, and the pods — and the shells inside them — do not notice"; reattach replays ≤ 1 MiB of the ring | Taken: the split itself. Not taken: the ring (below) and a process per pane |
| **phux** | one server process | "Hot upgrades re-exec and re-adopt live PTYs; cold restarts, crashes and reboots do not preserve PTYs." The upgrade blob is a frozen format and the candidate binary must parse it before the running one execs into it | Taken: the frozen handoff record, validated by the candidate first; the listening socket handed over |
| **systemd FD store** | the service manager keeps fds a service uploads (`sd_pid_notify_with_fds`, `FDSTORE=1`, `FDNAME=`), and hands them back on restart as `LISTEN_FDS` / `LISTEN_FDNAMES`; a stored fd that shows `POLLHUP`/`POLLERR` is dropped; state rides along in a memfd, saved "when state changes sufficiently" so it survives an abnormal exit | a restart job keeps the store; a stop clears it | Taken as the model: the holder is a per-namespace FD store with named fds, auto-drop on hangup, and state in memfds. Not used directly: the shells need a living parent that reports their exit status (keeping them alive under systemd needs `KillMode=process`, which systemd discourages, and loses exit statuses), macOS has no systemd, and one design serves both |
| **socket activation** | the manager owns the listening socket and passes it in (`LISTEN_FDS`) | connections queue in the backlog while the service restarts, so clients see no refusal | Taken: the holder owns the listening socket |
| **mosh** | `mosh-server` holds the PTY and a terminal emulator per connection | the server is the session; there is no restart that keeps the shell. Clients get the latest screen state, not a byte replay (no scrollback) | Taken: a reconnecting viewer gets the screen (a repaint), not a replay |
| **Eternal Terminal** | the server side keeps the shell across client reconnects | each side keeps a `BackedWriter` buffer of recent bytes and replays what the peer's byte count says it missed | Not taken for clients: a repaint is exact and cheaper than a replay buffer per connection |
| **WezTerm** | `wezterm-mux-server` holds the panes in one process; the GUI attaches over a unix domain | panes persist "until they are closed"; the docs want a compatible version on both ends; no restart keeps panes | Not taken (tmux's shape) |
| **kitty**, **Ghostty** | the app holds its own PTYs; no detached server | quitting the app ends the shells. Ghostty's contribution is libghostty-vt itself (which zmx, phux, hexe and termd build on), its environment practice and per-surface cgroup scopes ([Process trees](#process-trees)) | Taken: the environment and cgroup practice |

### Does the holder read the PTY? No.

The holder keeps each master fd open and never reads it. The brain reads and writes its own copy.

- **While no brain reads, nothing is lost.** The program's output waits in the kernel's PTY buffer
  (13.8 KB on the build machine, measured with a raw-mode PTY and no reader), then the program
  blocks in `write` until a brain reads again. A restarted brain resumes at exactly the byte the
  old one had not read. The only bytes lost are those the crashed brain had read but not yet saved
  (below), and termd counts them.
- **No extra copy.** Reading in the holder would move every byte through a second process (one
  more copy and context switch per chunk) at flood rates of hundreds of MB/s.
- **Nothing for output to crash.** The holder parses nothing a program writes, so no escape
  sequence, flood or malformed UTF-8 can reach its code.
- **No ring to leak.** hexe's ring is replayed to whoever attaches, so it clears and pauses the
  ring while a password is typed. With no ring there is no such hazard.

The cost is that a program blocks while no brain reads: about 100 ms during a restart, and until a
brain returns if none does. A frozen program is the honest state of a terminal nobody is
processing. tmux behaves the same when its server is wedged.

### Screens after a crash

The brain saves each terminal while it runs, so a restarted brain can bring the screen back:

- **Snapshot.** Every `snapshot_interval` (default 2 s), each terminal with new output since its
  last save encodes a libghostty snapshot on its owner thread, compresses it with LZ4 and writes it
  into a new anonymous shared-memory object sized to fit (Linux: a `memfd`, then sealed against
  writes and growth; macOS: `shm_open` of a random name, `shm_unlink` at once, sized once, which is
  all macOS allows, and written and read through a mapping). It sends that fd to the holder, which keeps the newest two per terminal and
  closes the older. The object is complete before it is sent, so a crash mid-encode leaves the
  previous one whole; there are no slots to tear. Its header carries a magic, the engine
  (`libghostty-vt/1.0.1` plus the snapshot format version), the terminal's id, the `seq` the
  snapshot is at, the length and a CRC-32. Shared memory, not a file: screens can hold what was
  typed at a prompt, and RAM-backed objects never reach a disk (beyond swap). Measured: a 120×40 terminal with a full 2 MiB history snapshots to 489 KB in
  0.3 ms; with a 10 MB history, 2.6 MB in 1.4 ms (decode 5 ms). LZ4 shrinks those to 37 KB and
  205 KB on build-log text. An idle prompt is 1.2 KB in 8 µs. The cost to the owner thread is
  well under 0.1% at a 2 s interval.
- **The seq high-water mark.** One fixed-size shared page (`seq_marks`, 64 KiB: `max_terminals`
  8,192 × 8 bytes), created by the holder at its start and handed to every brain, holds each
  terminal's `seq` as one relaxed atomic store at the terminal's slot, set to cover each read
  before it runs (FIONREAD-bounded; [as built](#holder-and-brain-as-built-2026-11-12)). A restarted
  brain knows how many bytes the dead brain read after its last snapshot:
  `unseen = high-water − snapshot seq`.
- **Restore.** The new brain decodes the newest valid slot if its engine string matches its own
  exactly (the snapshot format is outside libghostty's ABI promise), resizes it to the PTY's
  current size (`TIOCGWINSZ`, the kernel's truth), and resumes `seq` at the high-water mark, so
  `seq` never repeats. With no matching snapshot the terminal starts blank.
- **Redraw nudge.** Then termd sends `SIGWINCH` to the PTY's foreground process group (dtach's
  `winch` method and shpool's `simple` mode). Full-screen programs redraw everything; a shell
  redraws its prompt line. Output from the unseen bytes is missing from the screen and history.
  The status stream reports, per terminal, how it came back (`snapshot` or `blank`) and the
  unseen byte count.
- **Saved again.** A terminal restored from a snapshot or blank shows a screen no stored blob
  holds at its `seq`, so its owner saves one at the next interval even if the program stays quiet
  (the "new output since its last save" test alone would never fire). Without it every later crash
  restored the same stale snapshot and reported the same loss again (the verifier's 20 crashes
  counted one terminal's 950,706 lost bytes as 1,240,548).

### Screens after an upgrade: `g3d upgrade`

A planned replacement loses nothing, because the old brain hands over at an exact cut.

1. `g3d upgrade [--ns NS] [--binary PATH]` sends `upgrade` to the running brain. The reply means
   "accepted"; the client then reconnects and waits for a `WELCOME` with a higher brain
   generation, or for the status stream's `last_start` to say the upgrade failed.
2. The old brain asks the holder to start the candidate: `PATH`, else the path the holder was
   started from (a new file installed there; the holder never uses `/proc/self/exe`, which would
   name the old, replaced inode). The candidate says hello to the holder with its engine and the
   handoff formats it reads.
3. The old brain stops accepting connections (the listening socket stays in the holder, so new
   connections wait in its backlog) and stops each owner thread at a cut between PTY reads. Each
   terminal is encoded at its cut: a libghostty snapshot when the candidate's engine is the same,
   else the formatter's VT repaint with all of its history (exact screen and modes, styled-text
   history). The handoff record (per terminal: id, handle, pid, argv, cwd, created time, seq,
   title, pwd, colours, cell size, scrollback cap; plus the recent errors and counters) and the
   blobs go to the holder as memfds.
4. The candidate decodes and validates everything and tells the holder it is ready. Only then does
   the old brain close each connection with `ERROR` `restart` and exit. The candidate becomes the
   brain, starts reading the PTYs at each cut's `seq`, and starts accepting. No byte is skipped and
   `seq` continues exactly.
5. If the candidate exits, or isn't ready within `upgrade_deadline` (10 s), the holder kills it and
   the old brain resumes: it reopens accept and its owner threads read again. Connections were
   never dropped. The failure is in the log and in the status stream.

The handoff record is a format: every shape a release wrote stays decodable, and an append-only
fixture set holds one sample per release (phux's rule). The same applies to the holder record
below.

`g3d upgrade` is the only upgrade command. `g3d stop` (every shell dies) remains for tests and for
ending a namespace on purpose.

### If the brain never returns

The holder restarts a brain that exits without a handoff (a crash, a kill, a failed upgrade's
leftover) the way systemd restarts a failing service, using systemd's own defaults:

- restart after `brain_restart_delay` (100 ms, systemd's `RestartSec` default);
- at most `brain_start_burst` (5) starts in `brain_start_interval` (10 s), systemd's
  `DefaultStartLimitBurst` / `DefaultStartLimitIntervalSec`;
- past that limit, the brain is **failed**. The holder keeps retrying, slowly: after 30 s, then
  doubling to at most 10 min, forever. A fixed binary installed meanwhile is picked up at the next
  try. `SIGHUP` to the holder (the usual "reload" signal; its pid is in the lock file) retries
  now and resets the backoff, and `g3d upgrade` sends it when it finds the brain failed.
- While failed, the holder accepts connections itself and answers each with `ERROR`
  `brain_failed`, whose message names the brain's last exit, the log path and the holder's pid,
  then closes. Clients never hang on a silent socket. The close **lingers** (as an HTTP server's
  lingering close after an error response): the holder half-closes its write side, reads and
  discards what the client sends, and closes on the client's EOF or after
  `brain_failed_linger` (2 s; at most `brain_failed_linger_max`, 64, at once, the oldest closed
  first). Without it the holder answered and closed before the client's `HELLO`, which then
  failed with `EPIPE`: the doc's own minimal client raised `BrokenPipeError` and never read the
  message, and a C client that doesn't ignore `SIGPIPE` died (found by the verifier). The
  reference client (`g3d::Client`) also reads what is waiting after a failed `HELLO` write.
- The shells stay alive and freeze once their PTY buffers fill. The holder never kills a shell on
  its own. Idle exit still applies: a failed namespace with no terminals exits.
- **Watchdog.** The brain sends the holder `alive` every 5 s from its socket runtime. After
  `brain_watchdog` (30 s; 0 = off) without one, the holder sends `SIGABRT` (systemd's
  `WatchdogSignal` default, so a core dump shows where it hung), then `SIGKILL` 5 s later, and
  restarts the brain as after a crash.

### Riding a restart: clients

A brain restart drops every client connection; the holder and the listening socket stay. One rule
for every client, written into PROTOCOL.md ("Restarts"):

- On `ERROR` `restart` (planned), reconnect at once (with up to 100 ms of jitter, so a hundred
  connections don't arrive together). On a dropped connection, reconnect with backoff: 100 ms,
  doubling to 2 s, for up to `reconnect_window` (default 30 s, which covers a crash restart and the
  first crash-loop retries).
- `connect` succeeds while the holder lives, even before a brain accepts (the backlog). `ENOENT` or
  `ECONNREFUSED` means no holder: the namespace and its shells are gone.
- After `WELCOME`, compare `instance` with the one you had. The same instance means your terminals
  may still exist: re-`subscribe` by id (never `create … if_exists: adopt`, which would start a new
  program in a terminal that ended meanwhile). The `REPAINT` brings your screen back. `no_terminal`
  means that terminal ended. A different instance means a new namespace: your terminals are gone.
- Input is at most once. `INPUT` sent while disconnected is dropped, never replayed after the
  reconnect: a doubled command line is worse than a lost keystroke (hexe dedups input by
  `(epoch, seq)` for the same reason).
- A viewer keeps what it shows of each terminal during the window and calls a terminal lost only
  when the window ends or the instance changed. A client that gave up on a terminal can take it
  back later (a terminal with no owner is vacant) once its status connection sees a brain again.
- **Unknown is not empty.** Anything that lists terminals for a client to prune its own state
  against reports an error (not an empty list) when the holder answers but no brain does
  (`brain_failed`, a `WELCOME` timeout, the reconnect window). Only "nothing listens" is an empty
  namespace. Otherwise a brain restart would make a client forget the names and places it gave
  terminals that are still running.

### If the holder dies

Every master fd closes, the kernel hangs up each PTY, and every shell gets `SIGHUP`. That alone is
`tmux kill-server`, and it leaves running whatever ignores `SIGHUP` (a `trap '' HUP`, `nohup`, a
daemon that left the session), with no parent and no record. So the holder's death ends every
terminal's [tree](#process-trees) too: the service manager stops the holder's service when its main
process dies and ends what is left of its cgroup (`KillMode=control-group`: `SIGTERM` with
`SendSIGHUP=yes`, `SIGKILL` after `TimeoutStopSec=`, `--kill-grace`), and the brain, which sees the
hold link close, runs the close rule on every tree it knows before it exits (the only end a session
tree gets). Clients find nothing listening and report the namespace lost.

**Why the cgroup's answer and not the kernel's.** `PR_SET_PDEATHSIG` would make the kernel signal
each shell when the holder dies, but it reaches only the holder's direct children (the programs),
never what they started, and it is lost in a child that is set-uid (prctl(2)); the `trap '' HUP`
program a shell started, a `nohup` job and a `setsid` daemon all outlive it. A cgroup holds every
process a program started, however it forked, and the service manager watches it for the holder
(it is the holder's parent, so the holder's death is its `SIGCHLD`, and the kernel's
`cgroup.events` tells it when the cgroup has emptied): nothing of termd's needs to survive the
holder to end its trees. Without a service manager (macOS, a container) the brain is
that survivor, by session; a `SIGKILL` that takes the holder and the brain at once (`kill -9` of
both) leaves a session tree running there, which is the residual risk.

What makes the holder's death unlikely:

- **Little code, and no untrusted input.** The holder parses no program output and no client JSON.
  Its peers are the brain (over a socketpair, with a fuzzed decoder) and, only while the brain is
  failed, connections it answers with a fixed `ERROR` without reading them.
- **One thread, bounded state.** A `poll` loop over the hold link, the signal pipe, the listening
  socket (only while failed) and timers. Memory grows only with the terminal table.
- **Its own service** (Linux). The namespace's cgroup is its own, not the starter's: without it,
  termd and every shell lived in the cgroup of whatever started the daemon (on the build machine, a
  terminal window's transient scope), and a kill of that scope, or of that window's scope by oomd,
  ended them all. Inside it the holder, each brain and each terminal have a leaf of their own. The
  brain raises its own `oom_score_adj` by `brain_oom_score_adj` (300) above the holder's, so the
  kernel's OOM killer prefers the restartable process.
- **Signals.** It ignores `SIGINT`, `SIGQUIT`, `SIGTSTP` and `SIGPIPE`. `SIGHUP` retries the brain.
  `SIGTERM` stops the namespace (every shell dies), as `tmux kill-server` on `SIGTERM`.
- **It changes rarely**, and it changes by re-exec (below), never by a restart.
- **Panics abort.** Unwinding can't help a process whose death ends every shell; the panic is
  logged first.

### Versions between holder and brain

- The **hold protocol** (holder ↔ brain) is internal and versioned `[major, minor]` in its own
  hello. It uses the public frame header, JSON control payloads and fds in `SCM_RIGHTS` ancillary
  data. Minors only add messages and fields. A brain speaks exactly one major (no compatibility
  paths). A brain whose major differs from the holder's exits at hello and says so in the log; the
  holder treats it as failed.
- **Upgrading the holder** is a re-exec in place: `exec` keeps the pid, so the shells stay its
  children on the same PTYs and every fd it keeps stays open. Prior art: systemd's `daemon-reexec`
  serializes the manager's state to a file descriptor, keeps the fds it holds open across the
  `execve` and deserializes in the new image (`--deserialize=<fd>`); HAProxy's master
  (master-worker mode) re-execs itself on a reload, keeping its pid; nginx's binary upgrade (`USR2`) forks a new
  master that inherits the listening sockets by fd number, a new pid beside the old, which a
  holder can't do (the shells are the old process's children); phux re-execs and re-adopts its
  PTYs from a frozen blob the candidate parses first. tmux, zellij, shpool, WezTerm's mux, kitty and
  Ghostty have no in-place upgrade (a version mismatch means ending the sessions). `g3d upgrade
  --holder` does a brain upgrade with the holder as the candidate: the holder writes a trial record
  of itself (terminals, fds, pids, exit statuses, the store, the trees, the closes in progress,
  counters, instance id) to a sealed memfd and runs the new binary as `g3d-termd
  --check-holder-record <fd>`; once it has read the record and found every fd, the old brain hands
  every terminal off into the store; the check runs again on the final record (every handoff blob
  read as the new brain will); only then is the old brain told to commit, and when it has exited
  the holder clears `FD_CLOEXEC` on what it keeps and execs `g3d-termd --holder-resume <fd>`, which
  starts a brain of the new binary from the handoff. Nothing is irreversible before the commit: a
  check that refuses, fails or hangs leaves the old holder and brain serving with every connection
  open. `g3d upgrade` without `--holder` refuses, naming `--holder`, when the candidate's hold major
  differs from the running holder's.
- **Snapshots** restore only into the exact same engine. **Handoff and holder records** are
  frozen formats with append-only fixtures.
- `WELCOME` reports the daemon (brain) version, the holder's version and hold protocol, the
  `instance` (the holder's random id, fixed for its life, re-exec included) and the brain's
  `generation` (1 for the first brain, +1 per start).

### Spawning a terminal

The brain decides what to run ([Environment](#environment)): the resolved argv, the full
environment and the working directory. The holder runs it, because only the parent can reap a child
and report its status, and only the parent can signal a pid without racing its reuse. For each
spawn, the holder (single-threaded, so `fork` is safe):

- opens a PTY with `posix_openpt`, `grantpt`, `unlockpt`, sets `FD_CLOEXEC` on the master (macOS's
  `posix_openpt` takes no `O_CLOEXEC`), opens the slave, then sets `IUTF8` and the size
  (`TIOCSWINSZ`) before the child starts. The slave is opened first because macOS answers
  `TIOCSWINSZ` on a master whose slave was never opened with `ENOTTY` (found on an Apple Silicon Mac);
- forks. The child first joins its [tree](#process-trees)'s cgroup (Linux, under the namespace's
  service: it writes itself into its leaf's `cgroup.procs`), so nothing it starts can begin outside
  it. Then, using only async-signal-safe calls: `setsid`, `TIOCSCTTY` on the
  slave, `dup2` onto 0/1/2, every signal disposition back to default and the mask cleared (an
  ignored signal stays ignored across `exec`, so a holder that ignores `SIGINT` would otherwise
  hand every shell a dead Ctrl-C), the soft `RLIMIT_NOFILE` back to its value at the holder's
  start (the holder raises its own toward the hard limit, [Open files](#open-files); programs
  using `select()` break above 1024, so children get the original), close every fd above 2 (Linux: `close_range(3, ~0, 0)`; macOS,
  which has none: the list of the holder's open fds, taken just before the fork, which is exact
  because the holder is one thread; not a loop to `getdtablesize()`, which is 61,440 `fcntl`s on
  an Apple Silicon Mac), `chdir`, `execve` the resolved path. An exec
  failure reaches the holder through a close-on-exec pipe, and `create` fails with `spawn_failed`
  naming the errno;
- replies to the brain with the pid and a dup of the master fd; it keeps its own copy;
- holds the program from then on, so a `create` that fails in the brain after this point (no
  descriptor for the PTY itself or for the owner thread's wake, no thread, an emulator that can't
  be set up) ends it:
  the brain asks for a hangup and releases the terminal, and the client gets `spawn_failed`. A
  program left held with no owner thread ran on in no list and came back as a terminal nobody
  created at the next brain's start;
- reaps on `SIGCHLD` (`waitpid(-1, WNOHANG)` in a loop) and reports `exited {id, code | signal}`.
  It keeps the fd and the status until the brain, having read the PTY to EOF, releases the
  terminal; a brain that restarts in between still gets both.

Signals go through the holder: `kill` is the [close rule](#process-trees) on the terminal's tree, run
by the holder. Both the holder and the brain keep their copies of the PTY master open until the
program exits (the holder drops its copy on `reap` for killed or released terminals, and on `release`
after a natural exit; the brain drops its copy in `finish`), so closing the master does not inject a
kernel hangup `SIGHUP` on top of the close rule during normal cleanup, namespace end, a brain crash
or completed upgrade mid-kill, `Owner::abandon`, or a brain `release` before reap (the only
exceptions are `Holder::end`'s final bound expiring with trees still running, or the holder's own
death). Resize (`TIOCSWINSZ`) and I/O stay in the brain, on its own copy of the fd. A holder
downgrade (re-exec to an older holder binary that expects `master: None` for killed terminals)
mid-kill is unsupported.

### Open files

Each terminal costs both processes a few descriptors for its whole life: the holder its PTY master
and its two newest saved screens; the brain its copy of the master and its owner thread's wake (a
pipe off Linux: two descriptors), beside one for each client connection. The soft `RLIMIT_NOFILE` a shell hands down
is small where the hard limit is not (256 on macOS, 1024 on Linux), so a daemon that kept it ran out
at about a hundred terminals: `create` failed `spawn_failed` with "Too many open files" (found by
a native viewer at about 120 terminals from a default macOS shell).

- **Both raise their own soft limit at start, and log it** (`g3d_hold::raise_nofile`): `open files:
  soft limit 256 raised to 61440 (hard limit unlimited)`. Linux: to the hard limit. macOS: its hard
  limit is usually "unlimited", which its kernel doesn't mean (a process opens at most
  `kern.maxfilesperproc` files, 61,440 on an Apple Silicon Mac) and which setrlimit(2) says a soft limit may not
  be, so to the lesser of the hard limit and `kern.maxfilesperproc`, else `OPEN_MAX` (10,240). A
  raise the system refuses is logged with its reason, never passed over: the daemon then serves
  what the limit allows. A soft limit that arrives already above that ceiling (a shell can hand
  down a million) is left as it is and means nothing: the log says where the system really stops
  a process (`…; the system stops a process at 61440`), and everything the daemon reckons
  against its limit (a refusal's message, how many terminals a namespace may hold) uses that
  number (`g3d_hold::open_file_limit`). Found in the upgrade rehearsal: a brain started from
  such a shell said `limit 1048576`.
- **The brain raises its own** because the holder starts every process, the brain too, with the
  soft limit the daemon was started with (it has no way to tell a child that wants the raised
  one). Before this the brain ran at the starter's limit however high the holder's was, and it is
  the one that runs short first.
- **Nothing a daemon starts inherits the raise** (`g3d_hold::set_soft_nofile`): a terminal's
  program, the brain's candidates and the holder's record check get the starter's limit back
  between `fork` and `exec`, and so do the tools the brain runs to read the session (`busctl`,
  `launchctl`, `defaults`).

Measured on an Apple Silicon Mac (2026-11-27), a daemon started under `ulimit -S -n 256` with 150 terminals of `sleep`: the
holder held 163 descriptors and the brain 464, and a terminal's own `ulimit -n` read 256. The
system's own ceiling is next: macOS allows 511 PTYs in all (`kern.tty.ptmx_max`).

**At the limit** (the hard one, since both raise to it), a process that is handed a descriptor has
nowhere to put it, and the kernel closes it on the way: a `recvmsg` of `SCM_RIGHTS` into a full
table fails `EMSGSIZE` on macOS (the bytes stay for the next read) and returns the bytes with
`MSG_CTRUNC` on Linux. The hold link's reader takes both as "this frame's fds were lost" and hands
the frame on without them (`link::Msg::lost_fds`); the sender still has its own copies. It used to
fail there, which ended whichever process was reading:

- **The brain, handed a new terminal's PTY.** `create` answers `spawn_failed` (`termd's engine has
  no descriptor left for the terminal's PTY (open files: limit 64); its program was hung up`), the
  holder is told to hang the program up and let it go, and the brain serves on. Before, the brain
  exited (`hold link: Message too long (os error 40); exiting`), every connection closed, and the
  next brain restored a terminal nobody had been told of. With one or two descriptors free it is
  the owner thread's wake that fails, and with three a terminal starts (macOS: a PTY and a pipe).
- **The holder, handed a saved screen.** It keeps the screens it had, says so once per terminal in
  its log, and says when one is saved again. Before, it dropped the brain's link. It also tells
  the brain (hold 2.3, `snapshot_lost`; `snapshot_kept` for every one it does keep), and the
  brain's `saved_seq` is that answer: it moves when the holder says it holds the screen, not when
  the brain sends one. So the status document goes on saying where a crash would really restore
  the terminal to, an `unsaved` error names the terminal, and the owner thread tries again at
  each interval. (For a round the document ran ahead: the brain could not tell that a screen it
  sent had found no room.) Gate: `tests/status.rs`, a test hook that fills the holder's table for
  each read of the link while a file exists; `saved_seq` stays at the kept screen through
  several intervals, a crash then loses exactly `seq − saved_seq`, and with room again the next
  screen is kept.
- **A starting brain, handed the listener or a terminal.** It can't serve without them: it says
  which and exits, and the holder's count of failed starts and `brain_failed` take it from there.
- **A namespace's size.** A brain at its start holds more for a terminal than one that has
  settled: the PTY, the two saved screens the holder hands over with it until its owner thread
  has restored from one, and that thread's wake (`fds.rs`: five descriptors where a settled
  terminal is three, on macOS; four where it is two, on Linux). So a namespace grown to what a
  settled brain can hold did not come back whole. Tried under a hard limit of 96: 27 terminals
  ran, the brain was killed, and the next one logged `terminal t26: wake fd: Too many open files
  (os error 24); hanging up its program`: a restart ended a person's shell. `create` now
  answers `too_many` where the next start would stop fitting (`Server::room_for_another`): the
  terminals after it, times the start's cost each, plus what the brain holds of its own (counted
  at its start) and 8 to spare, against the limit. Under 96 that is 15 terminals (`this namespace
  holds 15 terminal(s) and can hold 15: an engine that starts with them … needs 5 descriptors
  for each … and 20 for itself, and its open-file limit is 96`), and all 15 come back (Linux,
  where the cost is 4: 19, and all 19). At the
  limits daemons really run at (61,440 on an Apple Silicon Mac, where the system has 511 PTYs; 524,288 under
  systemd) the count is far past anything else's.
  Chosen over a start that takes back what fits and names the rest: the refusal is arithmetic at
  the one place a namespace grows, the same on every start, and it leaves nothing to carry
  between brains; a start that leaves terminals behind leaves them running with no one reading
  them, which is the state this is meant to keep a person out of.
- **The holder, starting a brain.** It costs the holder two descriptors (the link's pair, closed
  again but for one end) and nothing per terminal: a message queued for a brain shares the
  descriptor the holder keeps (`holder.rs`, `Kept`), where it used to carry a `dup` of it. With
  the dups, handing over took as many descriptors again as the holder held, all at once, and
  the first `dup` to fail was an `expect`: the holder panicked, and its panic aborts. Thirty
  terminals with two saved screens each under a hard limit of 176 did it at the first brain
  restart (`holder panicked … dup: Too many open files`, every shell gone); the same thirty now
  come back, each from its newest screen.
- **A new connection.** It is told: `ERROR` `no_descriptors`, with the limit and what holds it,
  then the close. The brain keeps one descriptor spare (`fds::Spare`), and its slot is where
  such a connection lands for the length of the refusal. Before, `accept` simply failed, and
  the client got no word: macOS drops a connection whose `accept` fails (measured: the client
  read end of file 51 µs after its `HELLO`, and the connection was no longer in the backlog),
  and Linux leaves it waiting for a descriptor. Because of what macOS does, `accept` is never
  called without a free descriptor in hand: a probe (a second copy of the spare) says whether
  one is free beside the spare, and if not the spare is given up for two system calls. Nothing
  of the brain's own may take it in between: a saved screen's blob and an owner's wake are
  allocated under a lock the refusal holds alone (`fds::allocating`), and near the limit a
  `create` in flight finishes first. That was measured, not assumed: with eight terminals saving
  a screen every 5 ms at the limit, 7 to 9 of 4,000 connections were dropped unanswered until
  the lock; then none (and on Linux, 4,000 of 4,000 answered, with 49 connections fitting under a
  limit of 64). What is left is code that is not ours opening a file in that moment (a
  library, the log's rotation). Refusals are logged once a second at most, with their count,
  and the count is in the status document's errors.

### Process trees

A terminal's processes are one **tree**: its program and everything the program started, however it
forked. termd keeps each terminal's tree, so a close, the holder's death and a namespace's end reach
all of it, and the status says what runs (PROTOCOL.md's `daemon.trees`, `terminals[].processes`,
`daemon.leftovers`, `daemon.closes`).

- **Linux: a cgroup per terminal.** The normal practice for terminals is a cgroup each: Ghostty moves
  each surface into `app-ghostty-surface-transient-<pid>.scope` (its apprt/gtk/cgroup.zig calls
  `StartTransientUnit` with the child's pid, `ManagedOOMMemoryPressure=kill` and optional
  `MemoryHigh`/`TasksMax`, and the child polls its own cgroup for up to 250 ms before it execs;
  failure is soft, `linux-cgroup-hard-fail = false`), VTE each child into `vte-spawn-<uuid>.scope`,
  tmux built with systemd each pane into `tmux-spawn-<uuid>.scope`, and `systemd-run --scope` waits
  for its scope's start job before it execs the command. termd's namespace is one systemd user
  service with `Delegate=yes`, so its cgroup subtree is the holder's to manage (systemd's
  cgroup-delegation rules: a delegated unit makes its own sub-cgroups and keeps its processes in
  leaves): the holder in `holder`, each brain in `brain-<n>`, each terminal in `term-<handle>`. The
  forked child joins its leaf itself before `exec` (a write to `cgroup.procs`), which has neither
  the race between a spawn and a scope's start job nor a D-Bus call per terminal. Members are the
  leaf's `cgroup.procs`; the leaf's `cgroup.events` says when it empties (inotify); `cgroup.kill`
  ends it in one write a fork can't race.
- **macOS, and Linux with no service manager: the session.** The program is a session leader (its
  `setsid`), so its tree is the processes whose session id is its pid: on Linux a `/proc` scan, with
  the holder the terminals' subreaper (`PR_SET_CHILD_SUBREAPER`) so an orphan's end is a reap it
  hears; on macOS `proc_listallpids` and `getsid`. A process that leaves the session (`setsid`, a
  daemon's double fork) leaves the tree: the session is as far as a process can follow its
  descendants without cgroups, which is all tmux and screen kill on a close either.
- **The close rule** (`kill` and namespace end): one delivery of the asked signal (`SIGHUP`, what a
  closed tty sends) per process across the tree — one `kill(-fg)` to the PTY's foreground group
  (covering fresh forks into `fg` and a group whose leader has already exited), plus per-PID signals
  for walked tree members not in `fg` on both pre- and post-`kill(-fg)` `getpgid` reads (skipping
  `ESRCH` only; any other `getpgid` error falls back to per-PID, covering background jobs in other
  groups, `setsid` descendants in a cgroup, and group changes in either direction); `SIGTERM` to what
  is left after `--kill-term-after-ms` (0: at once, as systemd's `SendSIGHUP=yes` sends `SIGHUP`
  right after its `SIGTERM`; skipped when the asked signal was already `SIGTERM`); each followed by
  `SIGCONT`, so a stopped process acts on it (systemd.kill(5): `SIGTERM` "followed by `SIGCONT`"; the
  kernel's tty hangup does the same); `SIGKILL` to what is still left after `--kill-grace` (2 s: a
  closed window is not a service, whose `TimeoutStopSec` is 90 s). Both the holder and the brain keep
  their copies of the PTY master open until the program is reaped (and the brain finishes draining in
  `finish`), so closing the last master fd cannot inject an extra kernel `SIGHUP` during cleanup, on
  `kill --signal TERM`, on namespace end (`Holder::end`), on a brain crash or completed upgrade
  mid-kill, on `Owner::abandon`, or on a brain `release` arriving before reap (except if
  `Holder::end`'s final bound expires with trees still alive, or the holder itself dies): while
  open, a killed terminal still accepts `INPUT`, `paste` and `resize` until `exited`, a program
  that ignores `HUP` and `TERM` and exits only on PTY EOF waits for the `TERM` and `KILL`
  escalation, and with a paused `Flow::Block` subscriber a dying program blocked writing its
  shutdown output waits for `TERM` or `KILL` at `--kill-grace` instead of getting `EIO` at 100 ms.
  Whenever no live brain owner is reading a killed terminal's master (namespace end, a brain crash
  or completed upgrade mid-kill, or `release` before reap), the holder polls its master dup on
  `POLLIN` and reads-and-discards until EOF or reap so a flooding program finishes its signal
  handler instead of blocking in `write(2)` until `SIGKILL` (never draining a master a live brain
  owner is still reading); `Owner::abandon` similarly polls and drains its own dup while waiting
  for `Exited`. `Term.known` tracks only the running brain while `Term.candidate_known` tracks an
  upgrade candidate, so an aborted brain upgrade keeps delivering `exited` with exact exit status
  for mid-kill terminals, pre-`terms_done` `exited` messages for unknown handles are stashed and
  replayed into the new brain's close ring on `go`, and the owner's killing backstop waits for an
  active upgrade `cut` to `Resume`. A holder downgrade (re-exec to an older holder) mid-kill is
  unsupported. What each step reached is in the log and the status document, and a close that
  needed `SIGKILL` is an error (`killed`).
- **A program that exits on its own** leaves its `nohup` jobs running, as every terminal does
  (tmux, screen, Ghostty): they are the person's. termd lists them as **leftovers** until they end,
  and ends them with the namespace (the session's end, as logind's `KillUserProcesses=` ends a
  login session's). A namespace holding leftovers is not idle, so no timer ends them: as logind
  keeps a logged-out session's scope (`closing`) while its processes run (`KillUserProcesses=no`,
  its default), the namespace's idle exit waits until the last leftover has ended.
- **The holder's death** ends every tree: [If the holder dies](#if-the-holder-dies).

### Linux and macOS

One design; the platform seams are `cfg`-gated modules with one interface each. The macOS column is
proven on darwin-arm64 (macOS 27.2, an Apple Silicon Mac): `cargo test --workspace` (`tests/trees.rs`' session
tests and `tests/holder.rs` among them) passes there.

| Seam | Linux | macOS |
|---|---|---|
| socket directory | `/run/user/<uid>/g3d` when that is the user's, else `/tmp/g3d-<uid>`: from the uid, never the environment | `/tmp/g3d-<uid>` (there is no `/run/user`); one rule, no `cfg` |
| shared memory for snapshots, records and `seq_marks` | `memfd_create(MFD_CLOEXEC \| MFD_ALLOW_SEALING)`, sealed after writing | `shm_open` of a random name + `shm_unlink` at once, `ftruncate` once (macOS sizes a shm object only once), then `FD_CLOEXEC`. Bytes go in and out through a mapping: macOS refuses `pwrite`/`pread` on a shm object (`ESPIPE`). Its size reads back rounded up to a page (16 KiB), so a blob's length is its header's (`blob::read`) |
| close-on-exec at creation | atomic everywhere (`pipe2`, `accept4`, `SOCK_CLOEXEC`, `MSG_CMSG_CLOEXEC`) | none of those: set right after creation (`g3d_hold::pipe`, the PTY master, the hold link). Exact in the holder (one thread). The brain starts one program, `defaults` (the locale), once at start, while it is one thread and after the handoff's fds are close-on-exec, and no other |
| closing fds in a child | `close_range` | the pre-fork list ([Spawning a terminal](#spawning-a-terminal)) |
| `TIOCSWINSZ` on a fresh master | works at once | `ENOTTY` until the slave is opened: open the slave first, on both |
| process RSS (status) | `/proc/<pid>/statm` | `proc_pidinfo(PROC_PIDTASKINFO)`; tests use `ps -o rss=` on both and fail loud when it can't measure |
| process trees | a cgroup leaf per terminal in the namespace's delegated user service (`systemd-run --user`, [Process trees](#process-trees)) | the session (`proc_listallpids` + `getsid`, `proc_pidinfo` for names and zombies); a leftover's end is kqueue `NOTE_EXIT` on each member (`tree::ExitWatch`: no subreaper). Proven on an Apple Silicon Mac: a close ends the whole session, the holder's death every session, `processes` matches `ps` on the tty, a leftover holds an idle namespace until it ends, a `setsid`'d child leaves the tree (MACOS.md) |
| the daemon's own open-file limit ([Open files](#open-files)) | soft raised to hard | soft raised to the lesser of hard and `kern.maxfilesperproc`, else `OPEN_MAX`: an unlimited soft limit is not one macOS promises to take |
| OOM preference | brain raises `oom_score_adj` | none |
| process names | `PR_SET_NAME` | none (no `prctl`) |
| parent death | not `PR_SET_PDEATHSIG` (it reaches only direct children): the service manager ends the holder's cgroup when it dies, and the brain, seeing the hold link close, ends every tree | the brain ends every session tree; waiting on a process that isn't its child: `pidfd_open` + `poll` on Linux, kqueue `EVFILT_PROC` `NOTE_EXIT` on macOS |
| the holder's re-exec | `execv` keeping the record's fds; the listener checked with `SO_ACCEPTCONN` | the same; macOS declares `SO_ACCEPTCONN` and doesn't answer it, so the check reads the socket type. Proven on an Apple Silicon Mac: six re-execs keep the holder's pid, every shell's parent and tty, and its fd count flat after the second |
| `SCM_RIGHTS` receive | `MSG_CMSG_CLOEXEC` | no `MSG_CMSG_CLOEXEC`: the hold link sets `FD_CLOEXEC` right after `recvmsg`, in the holder and in the brain (no race: the row above) |
| peer credentials | `SO_PEERCRED` | `getpeereid`, which answers `ENOTCONN` once the client has closed (Linux still answers): such a connection is dropped without a log line |
| bytes queued on a PTY master (a read's bound, so the high-water mark is exact) | `FIONREAD` | `TIOCOUTQ` on the master: `FIONREAD` there answers 0 whatever is queued, which made every read and every `OUTPUT` frame one byte (floods about 50× slower; found on an Apple Silicon Mac) |
| errno in a forked child | `__errno_location` | `__error` |
| PTY buffer with no reader | 13.8 KB (measured) | 1,024 bytes (measured: the slave's write blocks past it) |
| canonical-mode line limit (`MAX_CANON`) | 4,095 bytes | 1,023 bytes: the excess and the line's end are lost (BEL per byte), so a canonical reader (`read`, `head -n1`, Python's `input()`) waits. Kernel line discipline: termd writes what it was given, documents the limit, and does not split. Raw-mode programs (line editors, vim, Claude Code) take input of any size (an Apple Silicon Mac's 256 KiB `INPUT` gate) |
| the session source (a creator with no environment) | the systemd user manager's environment, filtered to the allowlist | `launchctl getenv <name>` per allowlisted name (one `sh`, about 90 ms for 20 names), which holds what was `setenv`'d and the agents' sockets; plus the two a Mac session has that `getenv` never answers: `TMPDIR` as launchd gives every job (`confstr(_CS_DARWIN_USER_TEMP_DIR)`), and `LANG` from the user's `AppleLocale` when launchd has no locale (as Terminal.app, iTerm2 and Ghostty make it; tagged `AppleLocale`). Either platform falls back per name to the daemon's start value; see [Environment](#environment). Proven on an Apple Silicon Mac (`tests/env.rs`' launchd test, read only, in a GUI session; a daemon started from a stripped environment; `launchctl setenv` reaching the next create, by hand) |
| `PATH` when the base has none | `/etc/login.defs`' `ENV_PATH`, else `/usr/local/bin:/bin:/usr/bin` (util-linux `login`) | `/usr/bin:/bin` (`login`'s `_PATH_DEFPATH`) |
| default locale when none is set | `C.UTF-8` | the `AppleLocale` preference `.UTF-8`, else `C.UTF-8` |
| Option on a Mac keyboard (a browser client) | no Option key | the browser resolves Option into `text` (`å`, `altKey` set); the `key` op's `option_as_alt` (default `auto`) makes an Alt that typed a character Ghostty's default (`macos-option-as-alt = false`: `å` in every mode) and any other Alt Alt; `true` and `false` force one. termd makes `false` itself on both platforms, since libghostty reads the option only in a macOS build ([Keys and paste](#keys-and-paste-protocol-12)) |

## Environment

**A new terminal carries its creator's environment. A creator with none gets the desktop
session's.** One rule on both platforms; the session's source is the only platform difference.

- A caller with a shell (`g3d new`, any CLI client) sends its environment with `create`
  (`env_base`), and that is the base: a terminal started from your shell behaves like a subshell,
  the multiplexer convention (screen, dtach and abduco, zellij, tmux's first session).
  `g3d new --clean` asks for the other rule.
- A creator with no shell (a GUI viewer's "new terminal", an agent manager, tests) sends none, and the
  base is the desktop session's: start empty, copy an allowlist of names, each looked up afresh at
  every `create` in the platform's session source (Linux: the systemd user manager; macOS:
  `launchctl getenv`), a name the source lacks taking the daemon's start value for that name only.
- **The daemon's own start environment is never a base.** Nothing about who started termd leaks
  into terminals. That was S1's defect: its programs inherited whatever process first started the
  daemon (a client started from a dev shell handed every terminal that shell's virtualenv, its
  editor's IPC sockets, a `DISPLAY` from whenever it started; on an Apple Silicon Mac, Terminal.app's
  `TERM_PROGRAM=Apple_Terminal` and Rex's per-tab `REX_SESSION`/`REX_BLOCK`).

### What others do

- **Ghostty** (its `termio/Exec.zig` and apprt sources, vendored here): starts from its own
  process environment; on Linux removes what a desktop launch or systemd added
  (`GIO_LAUNCHED_DESKTOP_FILE[_PID]`, `DBUS_STARTER_*`, `INVOCATION_ID`, `JOURNAL_STREAM`,
  `NOTIFY_SOCKET`, its own GTK debug variables); removes `VTE_VERSION` "so children don't think
  they're under VTE"; sets `TERM`, `COLORTERM=truecolor`, `TERM_PROGRAM=ghostty`,
  `TERM_PROGRAM_VERSION`, and `PWD` to the working directory (as Konsole and kitty do, so a
  symlinked path keeps its name). `TERM=xterm-ghostty` only when its terminfo is found (it sets
  `TERMINFO` to its bundled copy), else `xterm-256color`. Its `+ssh` helper installs the terminfo
  on a remote host and otherwise falls back to `xterm-256color`, because "almost every system knows
  `xterm-256color`". The shell is `$SHELL` only when launched from a CLI, else the passwd entry;
  the working directory is home for a desktop launch. On macOS every terminal is a login shell
  through `/usr/bin/login -flp <user>` (with `-q` when `$HOME/.hushlogin` exists), because macOS users
  keep their setup in `$HOME/.bash_profile`; it also sets `LANG` from the system locale when it is
  unset. It sets `IUTF8` on every PTY ("NOT on by default on macOS"; on the build machine it is not
  on by default on Linux either).
- **tmux** (3.8 here): the server copies its start environment into a global environment; each
  session's environment comes from the client named in `update-environment` (default `DISPLAY
  KRB5CCNAME MSYSTEM SSH_ASKPASS SSH_AUTH_SOCK SSH_AGENT_PID SSH_CONNECTION WAYLAND_DISPLAY WINDOWID
  XAUTHORITY XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP XDG_SESSION_TYPE`), re-read at every attach for
  *new* windows only. `default-command` empty starts a **login** shell from `default-shell` (`$SHELL`,
  else `getpwuid`, else `/bin/sh`). It sets `TERM` from `default-terminal` (`tmux-256color`),
  `TERM_PROGRAM=tmux`, and `TMUX`. Running panes keep stale values, which tmux users work around by
  re-reading `show-environment -s` from a shell hook.
- **shpool**: `forward_env` copies `TERM`, `DISPLAY`, `LANG`, `SSH_AUTH_SOCK` from the attaching
  shell into **new** shells only; `SSH_AUTH_SOCK` becomes a per-session symlink re-pointed at each
  attach; `/etc/environment` is read; the initial `PATH` copies OpenSSH's; the default directory
  is home.
- **hexe**: a session's environment is captured from the shell that opened it and re-captured on
  every attach, for new panes; running panes keep theirs, "because a running process's environment
  cannot be rewritten from outside".
- **The Linux session.** PAM (`pam_systemd`, `pam_env`) sets up the login session; the systemd user
  manager's environment comes from `environment.d` plus what the desktop imports into it
  (`systemctl --user import-environment`, `dbus-update-activation-environment --systemd`). On the
  build machine (KDE Plasma, Wayland) it holds `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`,
  `DBUS_SESSION_BUS_ADDRESS`, `XDG_SESSION_*`, `XDG_CURRENT_DESKTOP`, the locale and the profile's
  variables. Units, and D-Bus-activated terminal servers such as GNOME Terminal's, start from it.
  `systemctl --user show-environment` prints it; reading it as JSON takes 11 ms with `busctl`.
- **mosh** refuses to start without a UTF-8 locale and passes the client's `LANG`/`LC_*` to the
  server. Debian's OpenSSH sends and accepts `LANG LC_*`.
- **A new session from a shell carries that shell's environment** in the multiplexers: screen and
  dtach/abduco fork the session from the client that asked, so its environment is the client's;
  zellij's server takes the environment of the client that starts a session; tmux's server copies
  its start environment (the first client's, which started it) into the global environment every
  session starts from. termd is long-lived and shared like tmux's server, so it gets the client's
  environment per `create`, not once at its own start.
- **A session built from nothing** in `login(1)`, `sshd` and sudo's `env_reset`: they clear the
  environment (login keeps only `TERM`; sudo keeps a short `env_keep` list), then set `HOME`,
  `SHELL`, `USER`, `LOGNAME` from passwd and a minimal `PATH` (`login.defs(5)`' `ENV_PATH`, read by
  shadow's and util-linux's `login`; macOS `login`'s `_PATH_DEFPATH`); the login shell's profile
  brings back the rest. termd's no-caller base is that, plus the desktop session's handles.
- **The session's handles, fresh**: `systemctl --user show-environment` (or busctl's read of the
  manager's `Environment`) on Linux; on macOS launchd holds the GUI session's variables, which
  `launchctl getenv NAME` reads one name at a time (`launchctl setenv` is how a person sets one for
  every GUI app). tmux's `update-environment` re-reads its list from the attaching client for the
  same reason: the handles change at each login.
- **`environment.d(5)`**: `NAME=value` lines with `${NAME}` (and `${NAME:-default}`,
  `${NAME:+alt}`) expanded from what came before, no shell; termd's `set` takes `${NAME}` only.
- **docker run `-e NAME`** passes the caller's `NAME`; `-e NAME=value` sets it. `g3d new -e`
  follows it.
- **The daemons that start shells** (from source, read by the macOS agent): tmux, WezTerm's mux
  server and shpool all start the default shell as a **login shell by argv0 `-<basename>`**, on
  every platform. WezTerm and shpool take the shell from the passwd entry (WezTerm drops `$SHELL`
  as possibly stale); WezTerm sets `TERM_PROGRAM=WezTerm` and removes `OLDPWD PWD SHLVL` (and by
  default the SSH variables, `mux_env_remove`); shpool starts from `env_clear()`.
- **macOS terminals**: Terminal.app, iTerm2 and Ghostty all start a login shell through
  `login -fpl <user>`, take the shell from passwd (via `login`), set their own `TERM_PROGRAM` and
  fill an unset `LANG` from the system locale.
- **Measured on macOS 27.2**, an interactive zsh's `env` in three cases. Terminal.app's
  shape (launchd's environment, then `login -pfl`): `PATH` from `path_helper` (`/etc/paths`,
  `/etc/paths.d`) plus `$HOME/.zprofile` (Homebrew's `shellenv`), and `LANG=C.UTF-8`, which this macOS's
  `/etc/zprofile` sets when unset. S1 termd started with launchd's environment (a LaunchAgent, or
  anything a GUI app starts): a non-login shell, so `PATH` is `/usr/bin:/bin:/usr/sbin:/sbin` plus
  `.zshrc` (no Homebrew, no `paths.d`), and **no `LANG`**, so `locale charmap` is `US-ASCII` and zsh
  shows typed non-ASCII as `<…>` escapes. S1 termd started from a Terminal.app shell: that shell's
  everything, including `TERM_PROGRAM=Apple_Terminal`, so Apple's `/etc/zshrc` sources
  `/etc/zshrc_Apple_Terminal` and every termd shell installs Terminal.app's OSC 7 hook and (with
  its `TERM_SESSION_ID`) shares one Terminal tab's `$HOME/.zsh_sessions` history. The same identity
  leak happens on Linux from Ghostty, Konsole or VS Code. `ssh-add -l` and the login keychain
  (`security find-generic-password`) work from a daemon inside the GUI session.

### The policy

A terminal's environment is built per `create`, in this order (later wins). Each variable keeps
the layer that set it, which `env` answers ([Seeing it](#seeing-it-g3d-env)).

| Layer | What | Why |
|---|---|---|
| 1. Base | **A caller's** (`create.env_base`, tag `caller`): its environment, as sent. **A creator with none** (tag `session`): start empty; copy the allowlist (`SESSION` in `env.rs`), no wider than the locale (`LANG`, `LC_*`) and the session's handles (`DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `XDG_SESSION_*`, `XDG_CURRENT_DESKTOP`, `SSH_AUTH_SOCK`, `TMPDIR`); `termd.toml`'s `pass` adds names and `drop` removes them. Each name is looked up at this `create` in the session source: **Linux**, the systemd user manager's environment (`busctl --user --json=short get-property org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager Environment`, filtered to the allowlist; via `systemd-user`); **macOS**, `launchctl getenv <name>` for each (one `sh` running them all; a prefix is asked as the names the daemon's start environment and POSIX's locale and XDG names give it; via `launchd`), `TMPDIR` as launchd gives each job (via `launchd`) and, when launchd has no locale, `LANG` from `AppleLocale` (via `AppleLocale`). **A name the source lacks takes the daemon's start value, for that name only** (via `daemon`), except the locale, which is one group: when the source has any of `LANG`, `LANGUAGE`, `LC_*`, none comes from the start values (a starter's `LC_ALL=C` under the session's `LANG` would make every terminal ASCII). A source that doesn't answer leaves every allowlisted name to the start values, warned. The account (`HOME`, `USER`, `LOGNAME`, `SHELL`) and `PATH` are the fill's (layer 3), not looked up | The multiplexer convention for a caller; `login(1)`'s for a creator with none, plus the desktop's handles fresh at every `create`, so a new terminal never carries a stale `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS` or `SSH_AUTH_SOCK` (the desktop re-imports them at each login). An allowlist, because the daemon's starter is an accident (an agent's shell carries `GIT_EDITOR=true`, an IPC token and its session ids; a shell tool its session id; a unit its cgroup's pressure file) and so is whatever someone imported into the user manager (an argument-less `systemctl --user import-environment` from a terminal imports that terminal's everything): no denylist names all of it. The per-name fallback keeps a session handle the source doesn't hold (a headless host's user manager has no `DISPLAY`; an SSH-forwarded agent is only in the starter's) without making the starter the base. Because every allowlisted name falls back so, the list holds only the session's own handles: a name that is the person's rather than the session's (`TZ`, the proxies, `XDG_CONFIG_HOME` and the other base directories, `KRB5CCNAME`, `LANGUAGE`) is absent from the Linux user manager, so it would always come from whoever started the daemon (a harness's scratch `XDG_CONFIG_HOME` reaching every terminal, the hazard the passwd fill exists for); the login shell's profile sets those, as after `login(1)`, and `pass` brings one back. macOS's `__CF_USER_TEXT_ENCODING` and `COMMAND_MODE` are left off too, measured on an Apple Silicon Mac: CoreFoundation sets the first itself as a program loads it (from the uid and `$HOME/.CFUserTextEncoding`, the same value launchd gives), and `pbcopy`/`pbpaste`, `defaults` and `open` with non-ASCII text are byte-identical with and without it; compat(5)'s default for the second is `unix2003`, and `ls`, `ps`, `pr` and `mv` behave the same unset as with it (MACOS.md). The status stream names the source |
| 2. Scrub | best effort: remove what points back at the creator's tab or process: another terminal, multiplexer, editor or agent (`TMUX`, `TMUX_PANE`, `STY`, `WINDOW`, `ZELLIJ*`, `VTE_VERSION`, `KONSOLE_*`, `ITERM_*`, `TERM_SESSION_ID`, `KITTY_*`, `WEZTERM_*`, `ALACRITTY_*`, `GHOSTTY_*`, `WT_SESSION`, `TERMINAL_EMULATOR`, `REX_*`, `VSCODE_*`, `NVIM`, `INSIDE_EMACS`, `CLAUDECODE`, `CLAUDE_CODE_*`, `CLAUDE_PID`, `CLAUDE_EFFORT`, `AI_AGENT`, rmuxai's agent identity `AGENT_NAME` and `AGENT_HOST`, `TERM`, `COLORTERM`, `TERM_PROGRAM*`, `TERMINFO`, `LC_TERMINAL`, `LC_TERMINAL_VERSION`, `COLORFGBG`, `WINDOWID`, `SHELL_SESSION_ID`, `TERMCAP`, GNOME Terminal's `GNOME_TERMINAL_*`, Windows Terminal's `WT_PROFILE_ID`, Tilix's `TILIX_ID`, Terminator's `TERMINATOR_*`, vim's `:terminal` `VIM_TERMINAL` and `VIM_SERVERNAME`, older Neovim's `NVIM_LISTEN_ADDRESS`); the creator's own terminal device (`SSH_TTY`, `GPG_TTY`); the app and launchd job that started it on macOS (`__CFBundleIdentifier`, `XPC_SERVICE_NAME`); launcher and unit state (systemd.exec(5)'s list: `INVOCATION_ID`, `JOURNAL_STREAM`, `NOTIFY_SOCKET`, `LISTEN_*`, `MANAGERPID`, `MANAGERPIDFDID`, `MAINPID`, `SYSTEMD_EXEC_PID`, `WATCHDOG_*`, `MEMORY_PRESSURE_*`, the `*_DIRECTORY` names, `FDSTORE`, `PIDFILE`, `TRIGGER_*`, `MONITOR_*`, `SERVICE_RESULT`, `EXIT_CODE`, `EXIT_STATUS`; and `DBUS_STARTER_*`, `GIO_LAUNCHED_DESKTOP_FILE*`, the startup tokens `DESKTOP_STARTUP_ID` and `XDG_ACTIVATION_TOKEN`); the parent shell's own state (`SHLVL`, `OLDPWD`, `PWD`, `_`, `COLUMNS`, `LINES`, atuin's per-shell `ATUIN_SESSION`, `ATUIN_HISTORY_ID`, `ATUIN_SHLVL`); termd's own controls (`G3D_TERMD_*`). Applies to both bases. Unlisted variables ride along | Ghostty's and WezTerm's lists plus the multiplexers' and editors' own markers, and the macOS agent's (iTerm2's `LC_TERMINAL*` is named `LC_` so that `ssh`'s `SendEnv LC_*` carries it; Terminal.app's `SHELL_SESSION_ID` keys its per-tab history; Rex's `REX_SESSION`/`REX_BLOCK` name its tab and block). A leaked `TERM_PROGRAM` makes Apple's `/etc/zshrc` install another terminal's integration (measured). A leaked `TMUX` makes programs talk to a tmux that isn't theirs; a leaked `VSCODE_IPC_HOOK_CLI` or `NVIM` points `code`/`nvim` at a dead socket; a leaked `CLAUDECODE` makes Claude Code think it is nested, and its `CLAUDE_CODE_MESSAGING_TOKEN` is a live IPC credential; a leaked `AGENT_NAME` (with its `AGENT_HOST`) makes `agent send`, `agent state` and rmuxai's status hook act as the agent whose shell created the terminal; a leaked `ATUIN_SESSION` makes every shell share the creator's history session (atuin's settings, `ATUIN_CONFIG_DIR` and the like, are the person's and ride along); a leaked `COLUMNS` overrides the real size; a startup token is single-use; `SSH_TTY` names the creator's terminal, and `GPG_TTY` sends pinentry there; a leaked `GNOME_TERMINAL_SCREEN` makes `gnome-terminal --tab` open its tab in the creator's window (Tilix's, Terminator's and Windows Terminal's ids the same), a leaked `VIM_SERVERNAME` or `NVIM_LISTEN_ADDRESS` sends `--remote` edits to the creator's editor, and screen's per-window `TERMCAP` describes screen, not this terminal. `TERMINFO` is set by kitty and Ghostty for their own children; a user's own terminfo goes in `$HOME/.terminfo` or `TERMINFO_DIRS`, which a caller's base carries and a profile sets. A convenience, not the safety mechanism (the no-caller allowlist is): tmux and screen remove only their own markers and pass the rest. The list is a constant in code (`SCRUB` in `env.rs`); `--env-scrub` adds names and `termd.toml`'s `pass` exempts them (a name, or a prefix ending in `*`). A request's `env` may set any name but layer 6's |
| 3. Fill | where the base has none (empty is none): `HOME`, `USER`, `LOGNAME` from `getpwuid` (via `passwd`); `PATH` as `login(1)` sets it (via `login`); `LANG` when no locale is set ([Locale](#locale); via `locale`). And `SHELL`, always: the shell chosen ([below](#the-shell-and-login-or-not); via `passwd`, `setting`, `base` or `default`) | What `login(1)` provides. A caller's own `HOME` or `PATH` is its subshell's and stays; a creator with none gets passwd's whatever the daemon's starter had (a test harness's overridden `HOME` would send every login shell to the wrong dotfiles) |
| 4. File | `termd.toml`'s `[env.set]` ([below](#the-config-file-termdtoml)) | A person's own names for every terminal, without a profile |
| 5. Request | the `create` request's `env` (validated, below); `null` removes; `g3d new -e` | The caller knows what this terminal is for |
| 6. termd's own | `TERM`, `COLORTERM=truecolor`, `TERM_PROGRAM=g3d-termd`, `TERM_PROGRAM_VERSION=<version>`, `G3D_TERMD_ID=<id>`, `G3D_TERMD_SOCKET=<socket>`, `PWD=<cwd>` | They describe this terminal, so nothing else may set them |

`g3d` run inside a termd terminal reaches that terminal's daemon through `G3D_TERMD_SOCKET` when no
`--ns`/`--socket` is given, as tmux's client finds its server through `TMUX`.

**Running shells are never rewritten.** No mechanism pushes new values into live terminals, and
termd keeps no per-namespace environment that `create` mutates (each terminal's tagged record is
what it started with, for `env`, never a source for the next). tmux's `update-environment` is the
convention rejected here: it changes the next window's environment, not the running ones, and the
fix it needs (a prompt hook that re-reads `show-environment`) is the workaround. A fresh base per
`create` makes new terminals right, and a running shell's environment is its own, as hexe says.

### The config file, termd.toml

`$XDG_CONFIG_HOME/g3d/termd.toml`, with `XDG_CONFIG_HOME` the session source's when it is an
absolute path (the XDG base directory spec ignores a relative one), else `$HOME/.config` with the home
from passwd: never the daemon's starter's environment. Resolved once per brain; `--config PATH`
(`G3D_TERMD_CONFIG`) names another. Parsed with the `toml` crate:

```toml
[env]
pass = ["EDITOR", "MY_*"]   # add to the no-caller allowlist; also exempt from the scrub
drop = ["TMPDIR"]           # take off the no-caller allowlist
[env.set]                   # every terminal, layer 4
GOPATH = "${HOME}/go"
```

- `pass` and `drop` take a `NAME` or a `PREFIX*` (`*` alone is refused: it would make the daemon's
  start environment the base). They adjust the allowlist only, so a caller's base is untouched
  (but for `pass`'s scrub exemption). On macOS a prefix passes the names the daemon's start
  environment holds: `launchctl getenv` takes exact names.
- `set` values take `${NAME}` and nothing else (no shell, no `$NAME`, no defaults), each from the
  environment as layers 1 to 3 left it; an unset name is empty (environment.d's rule). A layer-6
  name is refused.
- **Re-read on `create` when it changes** (its mtime, size or inode), so an edit reaches the next
  terminal without restarting anything; read nowhere else.
- **A bad file fails the create loudly**: `spawn_failed`, naming the file and the line (`termd.toml
  <path>: line 4: set TERM: termd's to set, …`), every `create` until it is fixed. A broken policy
  silently ignored would hand out environments the person didn't ask for; the status document's
  `daemon.env.config` (`state: "error"`, the `error`) and a warning say it until then.
- **termd logs its policy once at brain start**: the allowlist after the file, the source, the
  extra scrub, and the file (`none at <path>`, what it sets, or its error); and the file again
  whenever a `create` re-reads it.

### Seeing it: g3d env

`g3d env <id>` (the protocol's `env` op) prints the environment the terminal's program started
with, each variable tagged with its layer: `caller`, `session` (via `systemd-user`, `launchd`,
`AppleLocale` or `daemon`), `fill` (via `passwd`, `login`, `locale`, …), `file`, `request`, `termd`. termd keeps
that tagged list per terminal (a few KB, in the holder's record so it outlives a brain restart).
The status document's `daemon.env` says the policy's live state: the source, the config file and
the warnings.

### The shell, and login or not

- With no `argv`, the program is the user's shell: the passwd entry's shell (`getpwuid`, which on
  macOS reads the directory service, what `dscl . -read /Users/<user> UserShell` shows) when it
  names an executable, else the composed environment's `SHELL` when that is an absolute path to an
  executable, else `/bin/sh`. Whichever is chosen becomes `SHELL`, as `login(1)` sets it. The
  daemon setting `shell` (a path) overrides the passwd entry for a whole namespace.
  - Why passwd first: a daemon's `$SHELL` is whatever its starter had: an old value from before a
    `chsh`, or a `nix-shell`'s bash. The passwd entry is the account's truth, and a `chsh` takes
    effect at the next terminal without restarting anything. WezTerm's mux, shpool and Ghostty
    (outside a CLI launch) do the same; tmux's `$SHELL`-first order comes from a server started by
    the person's own shell, which a daemon started by a service or a GUI is not.
- **A login shell, on Linux and macOS: argv0 `-<basename>`** (`execve("/bin/zsh", ["-zsh"])`),
  the POSIX login convention that `login(1)` itself uses and every shell honours. This is what
  tmux, WezTerm's mux server and shpool do, the daemons that start shells, on every platform.
  - Why: termd is a daemon, and what it starts must not depend on who happened to start it (the
    macOS agent's third defect). The login shell runs the system's and the user's profile every
    time: on macOS `/etc/zprofile` runs `path_helper` (`/etc/paths`, `/etc/paths.d`) and fills
    `LANG`, and `$HOME/.zprofile` holds Homebrew's `shellenv`; on a headless Linux host it is the only
    place the profile's `PATH` comes from. Every SSH login is a login shell too, so people's
    dotfiles already work this way.
  - The cost on a Linux desktop, where the session base already carries the profile: the profile
    runs a second time, and a profile that prepends without checking repeats `PATH` entries. That
    is cosmetic (the same entries, the same order of precedence), and many profiles guard against
    it (Arch's `/etc/profile` `append_path`, zsh's `typeset -U path`). A missing `PATH` entry, the
    failure a non-login shell gives on a headless host or under launchd, breaks commands. The
    lesser footgun wins. `login_shell = false` restores the Linux desktop terminals' non-login
    habit for a person who wants it.
  - Not `login -flp` (Ghostty's, Terminal.app's and iTerm2's macOS form): `login(1)` opens a login
    *session* (a utmp entry, `setlogin`, a PAM session, a "Last login" banner unless
    `$HOME/.hushlogin`), which a GUI terminal window is and a daemon's terminal is not. The argv0 form
    gives the shell the same login behaviour without those.
- An explicit `argv` runs as given, never as a login shell and never wrapped, on both platforms. A
  caller that wants a login shell sends no `argv`.
- `argv[0]` without a slash is looked up in the composed environment's `PATH` (`execvpe`
  semantics: an empty or relative entry is the program's working directory), not the daemon's.
- **A client sends no `argv`** for a plain new terminal (sending its own `$SHELL` would bypass
  all of the above), and `g3d new` sends none unless given a command. The daemon is the one place
  that knows the user's shell.

### TERM and friends

`TERM=xterm-256color`, `COLORTERM=truecolor`, and termd's emulator answers terminfo queries as
`xterm-256color` (`set_terminfo_name`). `TERM` names what parses the bytes, and in raw mode that is
downstream of termd: a client's own emulator, or whatever terminal `g3d attach` runs in.
`xterm-ghostty` would invite sequences (Kitty keyboard, Kitty graphics) those parsers don't take,
and `ssh` carries `TERM` to hosts that lack its terminfo, which is the classic footgun Ghostty's own
`+ssh` helper exists to patch. `xterm-256color` is the fallback Ghostty itself chooses whenever the
terminfo is uncertain. If clients come to draw termd's cells (`cells`) and termd is the only parser,
`TERM` is reconsidered under Ghostty's rule (ship the terminfo, set `TERMINFO`, fall back to
`xterm-256color` across `ssh`). `term` (daemon setting) changes it for a whole namespace; a
`create` cannot, because the emulator's answers have to match it.

`TERM_PROGRAM=g3d-termd` with its version, as tmux sets `TERM_PROGRAM=tmux`: programs that key
behaviour on `TERM_PROGRAM` (Claude Code, Neovim) then see an honest unknown terminal instead of the
starter's (`ghostty`, `vscode`), whose features a client may not have.

### Locale

`LANG`, `LANGUAGE` and `LC_*` come from the base (a caller's; or the session's `LANG` and `LC_*`, taken as one group), the
config file and the client's `env`. When the
composed environment sets **none** of `LC_ALL`, `LC_CTYPE` and `LANG`, termd fills `LANG`:

- macOS: `<language>_<region>.UTF-8` from the user's locale (the `AppleLocale` preference, as
  Ghostty, iTerm2 and Terminal.app read it) when that locale is installed, else `C.UTF-8`;
- Linux: `C.UTF-8`.

The brain checks at start that the value loads (`newlocale(LC_CTYPE_MASK, …)`); if it doesn't, it
fills nothing and says so. `C.UTF-8` is built into glibc since 2.35, into musl, and into this
macOS (whose own `/etc/zprofile` sets it), so it is a locale the system has, not an invented one.
Filling matters for programs given as `argv` (no profile runs) and for a base with no locale (a
session source without one, a caller started from `env -i`); without
it the C locale is ASCII, and for a terminal that draws glyphs, an ASCII locale is the worst
default (zsh shows typed non-ASCII as `<…>` escapes; measured on an Apple Silicon Mac).

"Set" means non-empty, and a request whose `env` (or `termd.toml`'s `set`) names `LC_ALL`,
`LC_CTYPE` or `LANG` (even to remove it) has chosen, so nothing is filled.

A locale that **is** set is the person's choice and is never changed, even when it isn't UTF-8:
the terminal starts, and the status stream carries an environment warning. mosh refuses to start
in that case; a terminal that refuses to open is worse. `fill_locale = true` is a setting.

### SSH agent, display and bus variables

On a systemd desktop, `SSH_AUTH_SOCK` (when an agent runs), `DISPLAY`, `WAYLAND_DISPLAY` and
`DBUS_SESSION_BUS_ADDRESS` (`unix:path=$XDG_RUNTIME_DIR/bus`) are stable per login and come from
the session source, fresh at each no-caller `create`. The staleness tmux users hit comes from a
server that outlives the session it captured; here only running shells can hold old values, and
they are theirs.

A caller's terminal has the caller's own: `g3d new` from an SSH login hands the terminal that
login's agent socket, `DISPLAY` and `SSH_CONNECTION`, as `screen` or tmux's first session would,
and from a tmux pane below an old login, that pane's (possibly dead) ones, as a subshell there
would have. `g3d new --clean` is the way to the session's fresh values. A forwarded agent socket
dies with its SSH session, as in tmux; shpool's per-session symlink is the known remedy and is not
built while termd serves a local desktop.

Platform note, macOS: there is no user manager; launchd is the session source (`launchctl getenv`
per name, with `TMPDIR` and the locale as above; proven on an Apple Silicon Mac). launchd's `SSH_AUTH_SOCK` lives as long as the GUI login;
the login keychain is reachable from a daemon inside the GUI session (measured). A daemon first
started from an SSH login lives in that login's audit session, where the keychain is locked
(reported, not measured). termd is therefore started inside the GUI session: by a GUI client or a
Terminal shell today, and by a LaunchAgent in `gui/<uid>` (shpool's Homebrew service is one) if it
ever has to start on its own. Neither the start environment (never a base) nor the scrub lets a
Terminal-started daemon hand out Terminal.app's identity.

### Working directory

`create.cwd` when given (absolute, an existing searchable directory; anything else is
`bad_request` with the errno: a client that wants a fallback chooses it). Otherwise the account's
home directory from `getpwuid` (a new window opens at home, as Ghostty, shpool and Linux terminals
do), never the daemon's own (`/`); `/` only when that home doesn't exist, as `login(1)` does. `PWD` is set to it. A client that serves a
project passes its root; a client's own working directory says nothing about where a person
wants a shell.

### termios

`IUTF8` is set on every PTY before the program starts (Ghostty's practice; off by default on
Linux, measured here, and on macOS), so the kernel's line editor erases a whole UTF-8 character on
backspace in canonical mode (`cat`, `read`, password prompts). The rest stays the platform's
default (`VERASE` = `^?`, matching what xterm and termd's own key encoder send). Platform note:
macOS's bundled ncurses describes `xterm-256color` backspace as `^H`; the macOS agent checks
`kbs` against what termd's encoder and `g3d attach` send.

### What a client supplies at `create`, and how it is checked

- `env`: names match `[A-Za-z_][A-Za-z0-9_]*`; values contain no NUL and are at most 128 KiB each
  (Linux's `MAX_ARG_STRLEN`); argv plus environment total at most the host's `ARG_MAX`. A violation is
  `bad_request` (or `too_large`) naming the variable. The layer-6 names are reserved: setting or
  removing one is `bad_request` (the terminal's type and identity are termd's to state).
- `env_base`: the caller's environment, `{name: value}`, under the same name and size rules (its
  own `TERM` or `PWD` may be there; layer 6 replaces them). Absent: the creator has none, and the
  base is the session's. `{}`: an `env -i`-like terminal (the fill and termd's own only), for
  hermetic tests and agents that want nothing inherited.
- `cwd`, `argv` as above. The `create` reply reports the `argv` actually run (the resolved path
  first), `login` (whether it was started as a login shell) and the `cwd`.

Tests always use a caller's `env_base`, a daemon with `--env-source daemon`, or the session
stand-in (a test hook), and a scratch `--config`, so a test terminal never picks up the real
desktop session's environment or the person's `termd.toml` (one read-only test reads the real user
manager, into a terminal running `sleep`).

### Rejected, and why

- **Inheriting the starter's environment** (S1): the environment of whatever started the daemon
  is an accident, and it stays for the daemon's whole life. Not even as a fallback base: only an
  allowlisted name the session source lacks takes its start value.
- **The session's base for a caller, with SSH variables forwarded only from a live login** (the
  termd-ready build's `g3d::forward`: `SSH_CONNECTION` set and fds 0 to 2 on the login's own
  `SSH_TTY`): a heuristic about which of the caller's variables are fresh, where the multiplexers'
  convention is that a new session from a shell is that shell's. The caller's environment is the
  base; `--clean` is the explicit way to the session's.
- **`--env-keep` beside `termd.toml`'s `pass`**: two ways to name the same allowlist addition.
- **`update-environment`-style session environments**: they make the next window right and the
  running ones silently wrong, and need a shell-hook workaround.
- **A non-login default shell**: what Linux desktop terminals do, because their session already
  ran the profile. termd's base doesn't always have (launchd, a headless host, a no-caller base's
  login(1) `PATH`, an empty caller), and the result is a missing `PATH` and an ASCII locale (both
  measured on an Apple Silicon Mac).
- **`login -flp` from a daemon**: opens a login session (utmp, `setlogin`, PAM, a banner) for
  something that isn't one; argv0 `-<shell>` is the daemons' form.
- **`$SHELL` before passwd**: a daemon's `$SHELL` is its starter's, and outlives a `chsh`.
- **`TERM=xterm-ghostty` now**: breaks over `ssh` and promises a client's parser things it
  can't parse.
- **Inventing a locale**: termd fills only `C.UTF-8` (or the macOS user's own locale), only when
  nothing is set, and only after checking it loads; a guessed `en_US.UTF-8` can name a locale the
  system doesn't have, and perl and bash then warn at every start.

## Threading

`Terminal` is `!Send`, so it is created and used on exactly one thread. That thread is
the terminal's **owner thread**, and it does everything that touches the terminal:

```
                    ┌──────────── owner thread (one per terminal) ────────────┐
 PTY master ──read──▶ vt_write ─▶ effects: WRITE_PTY ─▶ PTY (DA/DSR answers)  │
                    │    │                 title/bell/pwd ─▶ events           │
                    │    └─▶ fan-out: Arc<[u8]> chunk + seq ─▶ each sub queue  │
 command queue ─────▶ create/kill/resize/subscribe/repaint/view/capture/input │
 (+ wake fd)        └──────────────────────────────────────────────────────────┘
                              ▲ commands                 │ per-subscription queues
                    ┌─────────┴─────── socket side (tokio) ▼─────────────────────┐
                    │ accept · per connection: frame reader, frame writer        │
                    └────────────────────────────────────────────────────────────┘
```

- The owner thread `poll`s two fds: the PTY master and a wake `eventfd` (a pipe off
  Linux). The socket side posts a command on a channel, then writes the wake fd.
- On readable PTY: read up to 64 KiB, `vt_write` it, hand the chunk (shared, not
  copied) with its `seq` to every raw subscriber's queue, then compare the few modes
  `modes` reports and emit an event if any changed. A new subscriber, and one that
  resyncs after a lag, gets the current `modes`, title and pwd as events. `vt_write` runs the effect
  callbacks synchronously on this thread. `on_pty_write` appends query answers to the
  thread's PTY write buffer, which goes to the PTY after the read is handled (callbacks
  can't re-enter the terminal).
- Input from clients goes through the same command queue, so all PTY writes come from
  one thread and keep their order. Writes are non-blocking with a buffer. A program that
  stops reading its input fills a capped buffer (16 MiB, `--input-buffer`), and further
  input is refused whole, `input_full`: an `INPUT` hears it in an `error` event, a `key` or
  a `mouse` in its reply, and a `paste` waits for room instead (zmx drops silently; we say
  so).
- Ordered operations (resize, repaint, view) run between reads, so each lands at an
  exact `seq`. That ordering makes the resize event exact, so a client never has to
  guess which bytes were written at which size.
- The socket side is a tokio runtime holding no terminal state: it parses frames, routes
  commands by handle, and drains each subscription's queue into its connection's writer.
  A `Terminal` never crosses into it.
- Blocking flow (`own` with `flow: "block"` in `mode: "raw"` or `"none"`): the owner thread stops
  polling the PTY for reads while the owner's queue is over its high mark, and the socket side wakes
  it when the queue drains below the low mark.
- **Cells sliding-window `FRAME_ACK` & `pace_hz` token-bucket pacing (protocol 1.14/1.15/1.16).**
  `mode: "cells"` is latest-wins for every role (always `flow: "lossy"`, never pauses PTY reads;
  explicit `flow: "block"` is refused `bad_request`), paced by two independent layers:
  1. **IO sliding window (`FRAME_ACK` `0x04`, `W = 3`, 1.15/1.16):** each cells subscription shares
     one `AtomicU32` ack counter between the connection reader and `Owner`: `ty::FRAME_ACK` performs
     a saturating atomic add of `count as u32` and wakes the owner thread only on a `0 -> >0` edge
     (zero command allocation, zero channel traffic, and zero `publish_subs()` work even under a
     `FRAME_ACK` flood). Each `(terminal, cells subscriber)` tracks `cells_inflight_window`
     through `g3d_wire::InflightWindow` (`0..=3`, `CELLS_INFLIGHT_WINDOW = 3`; initialized to `3`
     at subscribe via `InflightWindow::new()`, closed via `on_suspend()` / `empty()`, and restored
     to `3` via `on_unsuspend()` / `reset()` after draining `AtomicU32` on unsuspend and ahead of
     a lag-resync `FULL`). Incoming `FRAME_ACK(count)` is drained via `swap(0, AcqRel)` before
     `flush_cells` and before `poll()` and applied via `InflightWindow::on_ack` (saturating and
     capped at `3`). Every live non-`VIEW` `CELLS` frame sent — paced or forced (`subscribe`,
     `repaint`, `view` back to live, `resize`, lag resync, `unsuspend`, final screen before
     `exit`/`closed`) — consumes one slot via `InflightWindow::on_send` (saturating at `0`),
     while `VIEW` replies leave it unchanged.
  2. **Leading-edge token bucket (`pace_hz`, feature `pace`, 1.15):** each `mode: "cells"`
     subscription holds a continuous token bucket (`CELLS_BURST = 3.0`, starts full at `3.0`,
     reset to `3.0` on unsuspend and lag resync), refilling continuously at `pace_hz` (`1..=1000`,
     default `60` if omitted on `subscribe`, adjustable dynamically via `Op::SetPace` per-handle
     or `all: true`; `0` or `> 1000` rejected `bad_request` directing `0 Hz` callers to
     `Op::Suspend`) capped at `3.0`. Every live non-`VIEW` `CELLS` frame sent deducts `1.0` token
     floored at `0.0` (forced `FULL`s bypass token and window waits; `VIEW` leaves the bucket
     untouched). Idle keystrokes and rapid 3-frame bursts send at `0 ms`, while sustained floods
     coalesce in `libghostty-vt` at `pace_hz`. `Owner::run` folds the earliest `cells_pace_due`
     into `poll()` ONLY when an unsuspended live non-lagging cells subscriber has
     `has_pending && cells_inflight_window > 0 && pace_tokens < 1.0 && !observe_sync_output()`,
     yielding zero idle wakeups.
  On lossy lag, `mode: "cells"` reports only wire bytes of dropped `CELLS` frames (`0` when only
  events overflowed, never counting window-held output). Each `Owner` maintains a single lazy
  `CellsTracker` (`RenderState` + monotonic `epoch`, `rev`, and per-row `cur_row_gen` preserved
  across clean scroll shifts) drained once per sync (`RenderState::update` + `Snapshot::clean`), and
  each cells subscriber carries a small `CellsBaseline` (~400 B) so fast and slow viewers compute
  exact independent deltas without clearing each other's dirty rows and without any
  `RenderState::update` work while all viewers are gated by `cells_inflight_window == 0` or
  `pace_tokens < 1.0`. Paced flushes hold while `DECSET 2026` (`SYNC_OUTPUT`) is active (observed
  at PTY read boundaries, bounded to 1 s; frames released past the bound and the final exit screen
  clear `SYNC_ACTIVE` to `0` so clients do not hold them a second time). `Owner` also maintains a
  monotonic `cells_sync_epoch` (bumped on each observed `DECSET 2026` open via `MouseResetScanner`
  or a `false -> true` edge in `observe_sync_output`) alongside per-subscriber
  `Sub::cells_sync_epoch`: a live `CELLS` frame carries `cells_flags::USES_SYNC` (`0x80`) only when
  `sub.cells_sync_epoch != owner.cells_sync_epoch` (cache key `(baseline_key, uses_sync)` keeps
  shared bodies exact, and `VIEW` slices carry `0` without advancing `sub.cells_sync_epoch`), so a
  client that backs off its clear hold for plain programs is not re-latched until a program opens
  another update. `Owner::run` checks the atomic ack counters between PTY reads inside its 8-read
  burst, drains acks ahead of every queued command (so forced `FULL`s consume prior acks),
  pre-flushes before non-excluded commands, flushes any remaining pending acks/due frames once the
  command batch finishes, and drains acks before `poll()`, without adding a second
  command-dispatch site. Pre-1.14 clients asking for `mode: "cells"` are refused `unsupported`
  (keeping the `[1, 14]` floor in 1.15 for zero-downtime daemon-first rollout).
- The brain forks nothing: programs are started by the holder, which is single-threaded
  ([Spawning a terminal](#spawning-a-terminal)). An owner thread adopts the master fd the
  holder returns. The Pdeathsig trap in the plan (tokio's blocking pool retires the forking
  thread) can't arise, and pdeathsig isn't used.
- Each owner thread also saves its terminal for crash restore ([Screens after a
  crash](#screens-after-a-crash)) and publishes the counters the status stream reads.

## Bounded memory

| What | Bound |
|---|---|
| Primary-screen scrollback | `scrollback_bytes`, default 10,000,000 bytes (Ghostty's default), clamped to `max_scrollback` (default 64 MiB). Always set explicitly, never the library default. |
| Alternate screen | One screen, no scrollback (about one 400 KB page). |
| Idle history | After 30 s with no output, `compress(Incremental)` in steps until complete, restarted when `compression_activity` changes. Resident memory drops; contents don't change. |
| Unfinished input | `set_continuation_max_bytes(64 KiB)`. Needed for mid-sequence repaints. |
| Kitty images | `kitty_image_storage_limit` 0 (termd draws no images, and no client draws them yet). |
| Per subscription | Every frame counts: output, repaints and events. Lossy queue 4 MiB, then drop everything droppable, queue nothing until the subscriber has read what is left, then one `lagged` + repaint (or `size`) + state. Blocking owner (`raw`/`none` only): pause PTY reads at 1 MiB, resume at 256 KiB; a `take` demotes it to lossy. `cells` subscriptions are always latest-wins and paced by a `W = 3` IO sliding window + leading-edge `pace_hz` token bucket (never pausing the PTY; 4 MiB lossy limit kept as a wedged-socket backstop). BELs coalesce to one `bell` per read. |
| PTY input buffer | 16 MiB per terminal (whole frames accepted or refused). |
| Crash snapshots | two LZ4-compressed slots per terminal in memfds the holder keeps; about a tenth of the history's resident size on text (measured). The status stream reports the store's total. |
| Frames | 16 MiB payload. |

At the defaults, a terminal that has filled its history holds about 10 MB while it is busy and
about 1 MB once idle compression has run (measured on build-log text), plus one alternate page,
so 50 terminals with full histories cost about 50–100 MiB at rest and 500 MiB only if all of them
flood at once. The
flood gate checks daemon RSS with a ceiling, so a regression of the prototype's 44 GB kind
fails a test, not the machine.

## One connection, several terminals: no fairness between them

A stated limit, not built around: **a connection's frames go out in the order they were queued,
whichever terminal they belong to.** The flow limits are per subscription (lossy 4 MiB, a blocking
owner's 1 MiB high mark); the writer is per connection, one queue (`out.rs`, `ConnOut`). So on a
connection that subscribes to several terminals, a quiet terminal's next frame waits behind
whatever the busy ones have queued ahead of it, and that is bounded only by their limits: about
1 MiB for each blocked owner, up to 4 MiB for each lossy subscriber.

The wait is the bytes queued for the connection over the pace the client reads at. Measured on
an Apple Silicon Mac (2026-11-27, macOS 27.2, load average about 5 from other work; one run):
`tests/shared_socket.rs`, which is a measurement and runs only by name (`cargo test --features
g3d-termd/test-hooks -p g3d-termd --test shared_socket -- --ignored --nocapture`). One connection
owns N terminals running `yes` (flow `block`) and reads at a set pace; a marker typed into a quiet
terminal (`cat`) is timed from its `INPUT` to the `OUTPUT` that echoes it, 12 markers a row.
"Blocked" is how many floods termd had stopped reading, "queued" the bytes waiting for the
connection.

| floods | the connection reads (measured) | the quiet terminal is on | blocked | queued | wait: min | median | max |
|---|---|---|---|---|---|---|---|
| 0 | as fast as it can (0.0 MB/s) | the same connection | 0 | 0 KiB | 0.2 ms | 0.5 ms | 2.0 ms |
| 1 | as fast as it can (46.1 MB/s) | the same connection | 0 | 1 KiB | 0.1 ms | 0.1 ms | 0.1 ms |
| 2 | as fast as it can (49.5 MB/s) | the same connection | 0 | 2 KiB | 0.1 ms | 0.2 ms | 0.2 ms |
| 4 | as fast as it can (43.1 MB/s) | the same connection | 0 | 1 KiB | 0.1 ms | 0.2 ms | 17.0 ms |
| 8 | as fast as it can (34.4 MB/s) | the same connection | 0 | 3 KiB | 0.1 ms | 0.2 ms | 17.6 ms |
| 8 | as fast as it can (38.2 MB/s) | its own connection | 0 | 1 KiB | 0.1 ms | 0.2 ms | 0.8 ms |
| 0 | 32 MB/s (0.0) | the same connection | 0 | 0 KiB | 0.1 ms | 0.2 ms | 0.2 ms |
| 1 | 32 MB/s (26.6) | the same connection | 0 | 1 KiB | 0.1 ms | 0.2 ms | 23.7 ms |
| 2 | 32 MB/s (32.0) | the same connection | 2 | 1526 KiB | 19.2 ms | 41.4 ms | 63.2 ms |
| 4 | 32 MB/s (32.0) | the same connection | 3 | 3299 KiB | 93.0 ms | 104.6 ms | 111.5 ms |
| 8 | 32 MB/s (31.3) | the same connection | 6 | 6851 KiB | 118.8 ms | 218.5 ms | 252.8 ms |
| 8 | 32 MB/s (32.0) | its own connection | 7 | 7264 KiB | 0.2 ms | 0.2 ms | 0.3 ms |
| 0 | 8 MB/s (0.0) | the same connection | 0 | 0 KiB | 0.1 ms | 0.2 ms | 0.4 ms |
| 1 | 8 MB/s (8.0) | the same connection | 1 | 763 KiB | 0.5 ms | 70.5 ms | 106.1 ms |
| 2 | 8 MB/s (8.0) | the same connection | 2 | 1527 KiB | 139.9 ms | 192.8 ms | 215.9 ms |
| 4 | 8 MB/s (8.0) | the same connection | 4 | 3326 KiB | 262.9 ms | 419.7 ms | 463.9 ms |
| 8 | 8 MB/s (8.0) | the same connection | 8 | 6792 KiB | 785.6 ms | 853.3 ms | 905.5 ms |
| 8 | 8 MB/s (8.0) | its own connection | 8 | 6929 KiB | 0.1 ms | 0.2 ms | 1.7 ms |

What the rows say:

- The arithmetic holds: 8 floods read at 32 MB/s had 6851 KiB queued, and 6851 KiB ÷ 32 MB/s is
  219 ms against 218.5 measured. A flood that is held back keeps about 0.85 MiB queued (its high
  mark is 1 MiB, `--block-high`), so the wait grows by that much per flood, over the pace.
- A connection that reads faster than its floods produce (34 to 50 MB/s here) blocks none of them
  and a keystroke's echo waits 0.2 ms. The wait appears when the client is the slow side, which
  a client that parses and draws what it reads is, at some pace.
- A quiet terminal on its own connection waits 0.2 ms whatever the floods do. That is the way
  out today, and PROTOCOL.md's "Flow control" says so: one connection per terminal (`g3d attach`
  and `watch` have one terminal each), or `flow: "lossy"`, which trades
  the wait for dropped output and a repaint.

Who meets it: a client that puts many terminals on one socket and can fall behind their sum, a
native viewer drawing a wall of them from one connection being the one in sight. No client in
this repository does.

**What a fair writer would be** (a design to discuss; nothing of it is built): a queue per
subscription inside `ConnOut` and a writer that takes from them in turn, a bounded number of bytes
each (deficit round robin; a quantum near the 64 KiB read chunk), connection-level frames first.
A quiet terminal's frame would then wait for one quantum per busy terminal (by arithmetic, not
measurement: 8 floods at 8 MB/s, 8 × 64 KiB ÷ 8 MB/s, about 64 ms where 853 was measured), and
for nothing when its own queue is the only one that moved. What
it has to keep: each terminal's frames in their order, and the orders the protocol promises
between a stream and stream 0 (a `resize`'s `size` event and repaint before its `REPLY`, a
subscribe's `REPLY` before its `REPAINT`, `exit` and `closed` before a namespace's `ERROR`
`exiting`), which today fall out of one queue and would have to be carried on purpose: a reply
that belongs to a terminal riding that terminal's queue. And what it can't change: one socket is
one byte stream, so a frame once started is finished before another begins (a 16 MiB repaint
holds the socket for its length), and the kernel's socket buffer is first in, first out below
anything termd orders.

## Engine configuration (per terminal)

- `set_default_fg_color` / `bg` / `cursor` from `create.colors`, else the daemon's defaults
  (a dark palette). Without them,
  OSC 10/11 queries go unanswered, and programs that ask for the background colour to
  choose a light or dark theme (vim, Claude Code) wait for a timeout.
- `on_size` answers XTWINOPS from the size and `cell_px`. `on_xtversion` answers
  `g3d-termd <version>`. `set_terminfo_name("xterm-256color")` matches the `TERM` the
  child sees.
- `TERM=xterm-256color`; why, and when it is reconsidered, is in [TERM and
  friends](#term-and-friends).
- `set_title_report_enabled(false)` (title reports are a known injection vector).
  Clipboard reads (OSC 52 `?` and OSC 5522 reads) are refused: no `on_clipboard_read` handler is
  installed. Write-only clipboard updates (`on_clipboard_write`, bounded to `MAX_CLIPBOARD_BYTES`)
  are forwarded to `mode: "cells"` subscribers via `EVENT clipboard` (1.12).

## Defaults

Every default termd has, with its reason and the prior art it follows. Each is a setting: the
daemon reads `$XDG_CONFIG_HOME/g3d/termd.toml` (`$HOME/.config/g3d/termd.toml` when unset, on macOS
too, as Ghostty does) at start, flags override the file, and the brain re-reads the file at every
start, so `g3d upgrade` applies changes without ending a shell (phux applies `[defaults]` the same
way). The holder's own settings (`[holder]`) are read once when it starts. `g3d config` prints every
setting with its value, its default and where the value came from. Settings that apply per
terminal are fixed when the terminal is created. Until the file carries settings (not built yet:
it has `[env]` alone), every
setting is a `g3d-termd` flag, named below, which the holder passes to each brain; what is built is
in [Environment and defaults as built](#environment-and-defaults-as-built-2026-11-12).

| Setting | Default | Decision | Reason and prior art |
|---|---|---|---|
| namespace | `default` | keep | tmux's socket name is `default` |
| socket | `/run/user/<uid>/g3d/termd-<ns>.sock` when that runtime directory is the user's; else `/tmp/g3d-<uid>/termd-<ns>.sock`; found from the uid, never `$XDG_RUNTIME_DIR` or `$TMPDIR`; `G3D_TERMD_DIR` overrides; directories checked (owner, `0700`) | **change** (built for the path; the directory checks are the macOS branch's) | the XDG base-directory spec puts sockets in the runtime directory (shpool, hexe, zmx do), which logind makes `/run/user/<uid>`; read from the uid rather than `$XDG_RUNTIME_DIR` because a starter without that variable must find the same socket (tmux's rule doesn't vary with the session either); the fallback is tmux's `/tmp/tmux-<uid>` and its ownership check. `$TMPDIR` made Rust and Go disagree and was too long for `sun_path` on macOS ([One daemon per namespace](#one-daemon-per-namespace)) |
| socket and lock re-stamp | every hour (`utimes`), by the holder | **new** (from the macOS branch) | `/tmp` cleaners (macOS `tmp_cleaner`, 3 days; systemd-tmpfiles, 10 days) delete untouched regular files, and a lost lock means two daemons on one namespace. tmux survives the same cleaners because its socket's mtime moves with activity |
| lock | `<socket>.lock`, left in place after exit | keep | a lock file outliving its holder is harmless with `flock`; it now holds the holder's pid |
| log | `$XDG_STATE_HOME/g3d/termd-<ns>.log` (`$HOME/.local/state/…`), on Linux and macOS | keep | XDG puts logs in state. `$HOME/Library/Logs` (where Console looks) was considered for macOS; one rule on both systems is worth more, as the macOS agent argued and as Ghostty keeps `$HOME/.config` on macOS. The status document and `g3d status` print the path, so nobody has to know it |
| log size | rotate at 10 MiB, keep one previous file (`.log.1`); `--log-max-bytes`, 0 = never | **new** (S1 appends forever) | size-capped rotation is what logrotate and journald do; one previous file keeps the last crash's context |
| log line | `2026-11-12T15:25:13.751-06:00 holder[1230122] message` | **change** (S1: `[termd 1794518713.751]`, raw epoch seconds) | RFC 3339 is the normal form (journalctl's `short-iso-precise`); local time with its offset reads at a glance and is still unambiguous. The role (`holder`/`brain`) and pid tell the two processes apart in one file. Values print as values: S1's `ended: code Some(0) signal None` becomes `ended: code 0` |
| idle exit | 300 s with no terminals, no leftovers and no connections but status followers; 0 = never | keep (status followers newly don't count; leftovers keep it) | a leftover is a person's job (a `nohup`): ending the namespace over it would end the job, so it waits, as logind keeps a closing session while its processes run (`KillUserProcesses=no`). The rest works:  the `default` namespace started 15:25:13, its `hello-world` exited 15:25:27, and the daemon logged `exiting: no terminals and no connections for 300s` at 15:30:27 (the log, the socket gone, the lock left). tmux's `exit-empty` exits at once; the 5 min grace absorbs a client's restart, and an empty exit is when a new binary takes over |
| scrollback | 10,000,000 bytes per terminal (`create.scrollback_bytes`, `--scrollback`); clamp `--max-scrollback` 64 MiB | **change** (S1: 2 MiB, clamp 16 MiB) | 10 MB is Ghostty's own `scrollback-limit` default. 2 MiB held only ~1.6k rows of 120-column text (measured), less than tmux's `history-limit` of 2000 lines; 10 MB holds ~9.3k (VTE and Alacritty keep 10,000 lines). Idle compression keeps it cheap: a full 10 MB history went from 9.9 MB to 0.86 MB resident (measured, build-log text). The clamp guards against a runaway request, not taste |
| idle compression | after 30 s with no output | keep | libghostty's incremental compression; contents unchanged |
| lossy queue | 4 MiB per subscription (`--lossy-queue`) | keep, now a setting | about a second of a flood at a drawing viewer's pace; hexe's ring and payload cap are 4 MiB too |
| blocking owner | pause reads at 1 MiB queued, resume at 256 KiB (`--block-high`, `--block-low`) | keep, now a setting | high/low watermarks; the 4:1 gap avoids flapping |
| PTY input buffer | 16 MiB per terminal (`--input-buffer`); a whole `INPUT` frame is accepted or refused (`input_full`); a paste waits for room instead | **change** (S1: 1 MiB) | hexe grows its PTY write buffer to 16 MiB "rather than dropping input": a torn bracketed paste (a lost `ESC [201~`) leaves the shell swallowing every later key. A paste larger than it streams through it at the program's pace (xterm's and Ghostty's write queues), so the buffer bounds memory, not a paste; the memory is used only while a program stops reading |
| paste chunk | 1 MiB of text per `paste` request (`g3d paste --chunk`; capped so a chunk of control characters fits `max_frame` as JSON) | **new** | one chunk in flight per terminal, each a sixteenth of the input buffer: the flow control's step, small enough that no message holds a whole clipboard |
| paste timeout | 60 s (`--paste-timeout-ms`, 0 = never): a streamed paste whose writer sends no next chunk this long after termd answered the last ends, closed, and what was held behind it follows | **new** | nginx's `client_body_timeout` (60 s between two reads of a request body): a writer that stays connected and sends nothing would otherwise hold every other writer's typing behind its paste forever. A client that knows its paste's source went away (a closed window) should end the paste itself; the timeout is for any other |
| max frame | 16 MiB | keep | |
| read chunk | 64 KiB | keep | one Linux pipe's worth; keeps a flood's per-read latency small |
| continuation | 64 KiB | keep | needed for mid-sequence repaints and snapshots |
| close rule | `SIGHUP` (or the asked signal) to the whole tree, `SIGTERM` to what is left at once (`--kill-term-after-ms` 0), each followed by `SIGCONT`, `SIGKILL` after 2 s (`--kill-grace`) | **change** (S1: `SIGHUP` to two process groups, `SIGKILL` to them after 2 s) | a close reaches the whole tree ([Process trees](#process-trees)); `SIGHUP` first is what a closed tty sends; `SIGTERM` right after it is systemd's `SendSIGHUP=yes` order turned round; `SIGCONT` after each is systemd's kill (systemd.kill(5)) and the kernel's hangup, so a stopped job ends too; a kill always ends: systemd's stop timeout (90 s) is for services, not a closed window |
| default colours, `cell_px` | a dark palette (`create.colors` overrides); `[8, 16]` | keep | OSC 10/11 and `CSI 14 t` must answer without waiting |
| `TERM` | `xterm-256color` (`--term`; also the emulator's terminfo name, kept per terminal) | keep | [Environment](#environment) |
| detach | `Ctrl-\` twice (`g3d attach`; `--detach-key`, `G3D_DETACH_KEY`) | keep | dtach, abduco and zmx detach on `Ctrl-\`; pressing it twice keeps a single `Ctrl-\` (the program's `SIGQUIT`) one key away: the first press is held, any other key sends both. Platform note: on some non-US macOS layouts `\` needs Option, so the macOS agent checks it is typeable and the setting is the escape hatch |
| start wait | a client that starts the daemon retries for 3 s, 20 ms doubling to 250 ms | keep | |
| brain restart | 100 ms; at most 5 starts in 10 s; then 30 s doubling to 10 min | **new** | systemd's `RestartSec`, `DefaultStartLimitBurst` and `DefaultStartLimitIntervalSec` |
| refused connection linger (brain failed) | 2 s after the `ERROR`, at most 64 at once (`--brain-failed-linger-ms`, `--brain-failed-linger-max`) | **new** | an HTTP server's lingering close after an error response: long enough for any client to write `HELLO` and read; bounded so a connect storm costs fds, not memory |
| brain watchdog | 30 s; `SIGABRT`, then `SIGKILL` 5 s later | **new** | systemd's `WatchdogSec` / `WatchdogSignal` practice; generous so a loaded machine doesn't trip it |
| brain OOM preference | `oom_score_adj` +300 over the holder (Linux); `--brain-oom-score-adj` | **new** | the restartable process should be the one the kernel picks |
| most terminals | 8,192 per namespace (`--max-terminals`; the `seq_marks` page is 8 B each, 64 KiB) | **new** | far above any wall or desk; the page stays one small fixed allocation the holder never grows |
| process trees | `auto` (`--cgroups`): Linux under a systemd user manager, a cgroup leaf per terminal in the namespace's delegated service; else the session. The manager has 3 s to start the service (`--service-start-timeout-ms`), else the double fork | **new** | Ghostty, VTE and tmux put each child in its own cgroup; systemd's delegation is the normal way for a service to manage sub-cgroups; failure is soft, as Ghostty's `linux-cgroup-hard-fail = false` |
| holder upgrade | the same deadline as a brain's (`--upgrade-deadline` 10 s), from the request to the final record's check | **new** | |
| snapshot interval | 2 s, terminals with new output only, LZ4 (`--snapshot-interval-ms`, 0 = never) | **new** | bounds what a crash loses to two seconds of parsed output, at < 0.1% of an owner thread (measured) |
| upgrade deadline | 10 s for the candidate to report ready | **new** | |
| client reconnect | 100 ms doubling to 2 s, for 30 s (`g3d --reconnect-window`, `G3D_RECONNECT_WINDOW`) | **new** | covers a crash restart plus the first crash-loop retries |
| environment base | a caller's own (`create.env_base`; `g3d new` sends its environment, `--clean` none); for a creator with none, the session's allowlist, each name fresh from the session source, else the daemon's start value for that name | **new** | screen, dtach/abduco, zellij and tmux's first session start a session from the asking shell's environment; `login(1)`, `sshd` and sudo's `env_reset` build one from a known set; [Environment](#environment) |
| session source | `auto` (the systemd user manager on Linux, launchd on macOS); `--env-source auto\|daemon`, `G3D_TERMD_ENV_SOURCE` | **new** | [Environment](#environment) |
| session source wait | 1 s per no-caller `create` (`--env-manager-timeout-ms`), then the daemon's start values, logged | **new** | the D-Bus call takes 11 ms here; a source that hangs must not hang a `create` for long |
| config file | `$XDG_CONFIG_HOME/g3d/termd.toml` (`--config`, `G3D_TERMD_CONFIG`), `[env]` `pass`/`drop`/`set`; re-read on change; a bad file fails creates | **new** | the XDG base directory spec (tmux's `$HOME/.config/tmux/tmux.conf`, zellij's `$HOME/.config/zellij`); environment.d's `${NAME}`; [The config file](#the-config-file-termdtoml) |
| default program | the passwd shell, as a login shell (argv0 `-<basename>`); `--shell`, `--login-shell true` | **change** (S1: the daemon's `$SHELL`, non-login; its first client sent its own `$SHELL`) | tmux, WezTerm's mux and shpool; [The shell, and login or not](#the-shell-and-login-or-not) |
| locale fill | `LANG=C.UTF-8` (macOS: the user's locale) only when no locale is set and it loads; `--fill-locale true` | **new** | Ghostty, iTerm2, Terminal.app, and this macOS's own `/etc/zprofile`; [Locale](#locale) |
| environment scrub | Ghostty's, WezTerm's and the multiplexers' identity, the creator's tab and process, launcher and parent-shell variables; `--env-scrub` adds, `termd.toml` `pass` exempts | **new** | [The policy](#the-policy) |
| `TERM_PROGRAM` | `g3d-termd` + `TERM_PROGRAM_VERSION` | **new** (S1 left the starter's) | tmux, WezTerm, Ghostty each name themselves; [TERM and friends](#term-and-friends) |
| default cwd | the account's home | **change** (S1: the daemon's, `/`) | [Environment](#environment) |
| status interval | 1 s (a follower may ask for 250 ms to 60 s: `--status-interval-ms`, `--status-min-interval-ms`, `--status-max-interval-ms`); keepalive 30 s (`--status-keepalive-ms`) | **new** | one push a second is what `top` and `htop` refresh at by default and what a person reads; 250 ms bounds a follower's cost at four documents a second; a 30 s keepalive matches a client's reconnect window and keeps gauges from going stale. [Status](#status) |
| status rate window | bytes over the last 5 s (`--status-rate-window-ms`) | **new** | the load-average idea at a human scale: long enough that a prompt's echo doesn't flicker the rate, short enough that a finished flood reads idle within seconds |
| recent errors | the last 32 distinct, with counts (`--status-errors`) | **new** | a log storm brake's coalescing, applied to the daemon |
| recent closes | the last 16 closes' steps (`--status-closes`) | **new** | enough to see what the last few closes had to kill, bounded like the errors |
| ended ring | the last 256 closed terminals (`--ended-ring`, max 32,768), keyed by `(id, created_at)` in the holder | **new** | survives brain restarts and holder re-execs (record 1.1) so reconnecting viewers learn exact exit details via `WireError.ended` without disk persistence or id-reuse confusion; clamped so a full hold `welcome` fits within `max_frame` |

## Status

The daemon publishes one status document that any client can render as it is: no client lists
terminals, then asks each one for its state, then polls. The shape is PROTOCOL.md's ["Status"
(1.1)](./PROTOCOL.md#status-11); this is how it is made and carried.

### In the daemon

- Each owner thread keeps its terminal's counters where the socket side can read them without a
  command round trip: `seq`, input bytes, flow state, title, size, the alternate screen, memory
  use (sampled on its own idle tick). The socket side already knows every subscription's queue,
  role and lag count. A status tick reads those; it never wakes an idle owner thread.
- Rates (`out_bps`, `in_bps`) are byte deltas over the last 5 s, sampled at each tick.
- The brain builds the document once per tick and sends the same bytes to every follower. One
  serialization serves every client, at any number of clients.
- A push happens when something changed since the last one, and no sooner than the follower's
  interval (default 1 s). "Changed" means any field except the sampled gauges (RSS, a terminal's
  memory and history rows, rates) changed, or a rate crossed zero; while any terminal is producing
  output, every interval counts as changed so its rate stays live. (History rows were not a gauge
  at first, though an owner thread samples them with the memory, about once a second: the sample
  after a burst of output then pushed a document of its own, up to a second and a half after the
  output had ended. The document sent when the rate reaches zero carries the final count.) When nothing happens, a keepalive every 30 s carries
  fresh gauges. A quiet daemon therefore sends nothing but keepalives.
- RSS of the holder and the brain comes from `/proc/<pid>/statm` on Linux and `proc_pidinfo` on
  macOS (a `cfg` seam).
- Recent errors are a ring of the last 32 distinct `(code, terminal)` pairs with first and last
  times and a count: owner-thread panics, spawn failures, `input_full`, lags, brain restarts and
  why, failed upgrades, environment warnings, and a close that needed `SIGKILL` (`killed`).
- `g3d status [--json] [--follow]` renders it in a terminal: a header (daemon, holder, brain), one
  row per terminal, the recent errors.

### For a viewer

A viewer keeps one status connection per namespace with `status_follow`, separate from its
terminals' connections. A status follower doesn't keep an empty daemon alive
([Lifetime](#lifetime)), and it never starts the daemon to follow it: while nothing listens, it
dials again every few seconds (a failed `connect` costs a syscall). From its side of the socket it
can tell a person what state the namespace is in, which the document alone can't:

- **ok**: a brain answers;
- **absent**: nothing listens, and the last document listed no terminals or said `exiting` (or
  there never was one). Normal: an empty namespace that left by idle exit;
- **restarting**: a holder is there but no brain yet, or a planned restart, for a few seconds;
- **unreachable**: the same, past that;
- **failed**: the holder answered `brain_failed` (shells alive, frozen; `g3d upgrade` retries);
- **lost**: the last document listed terminals, had no `exiting`, and now nothing listens (the
  holder died, and its shells with it).

The last document stays useful through a restart (`restarting`, `unreachable`, `failed`): its
terminals may still be there, so a viewer can keep their rows, dimmed. A version it ships that
differs from the running daemon's is worth showing, with `g3d upgrade` named; a viewer never
upgrades a daemon itself. `WELCOME.features` says which input ops (`key`, `paste`, `mouse`) the
brain answering now has; a viewer whose typing needs one the brain lacks should say so rather than
drop keys.

## The terminal set as events (protocol 1.8)

`terminals_follow` (PROTOCOL.md's section of that name) is for a client that must act when a
terminal appears or goes, such as a supervisor publishing "this agent's terminal is gone", and
would otherwise read `list` or the status document on a timer: polling by another name. It says
only what changed in the set, when it changes, and nothing between.

- **One lock** (`crates/g3d-termd/src/feed.rs`, `Feed`, in the `Registry`). It holds the set a
  follower is told about (the terminals announced and not yet closed, a map of their `TermRef`s)
  and every follower. A terminal joins the set and its `created` is queued to every follower under
  it; it leaves and its `closed` is queued under it; a `terminals_follow` reads the set into its
  reply and queues that reply, and registers the follower, under it. So the set and the events
  meet with no gap or overlap, and every follower's queue gets the changes in one order. The set
  is not the registry's: a terminal is in the registry from before its owner thread has an
  emulator (its size is not known yet), and a start that fails leaves it again; it is announced
  only once it serves.
- **Who says it.** The terminal's owner thread: `created` once `Owner::new` has made the terminal
  (before the `started` that answers `create`, so a creator that follows hears it before its
  reply), `exited` and `closed` in `finish`, where its subscribers get `exit` and `closed`. The
  terminal leaves the registry under the feed's lock (`Feed::closed` runs the removal), so a
  follower that lists after `closed` finds it gone, and a `create` that reuses the id (possible from
  the moment it left the registry) is announced after the old handle's `closed`: a supervisor that
  respawns under one name never sees the new terminal before the old one's end. Every close
  goes through `finish`, a panic's included, so each announced terminal gets exactly one `closed`;
  one thread per terminal makes its own events ordered.
- **No dropping, a bound.** Events go to a follower as `Keep` frames counted against a
  `SubShared::counted()` (a queue count with no owner thread to wake), never dropped or merged.
  One that would take its unwritten terminal events past `--terminals-follow-queue` (1 MiB; a
  `created` is about 300 bytes) gets `terminals_lagged`, uncounted, and nothing more until it
  follows again, which answers a fresh set: a bounded queue, and a client that can always get the
  truth back. A follower with nothing waiting always gets the next event, so no bound (0
  included) lags a follower that keeps up. The count is the follower's own events, not the connection's queue: a connection
  that also subscribes is held up by its floods ([One connection, several
  terminals](#one-connection-several-terminals-no-fairness-between-them)), which a client avoids by
  following on its own connection.
- **Passive.** A connection that follows (the set, the status document), pings and asks for
  `status`, and nothing else, doesn't keep an empty namespace (`count_passive` in `server.rs`,
  after each request; before it, for an op that makes the connection active).
- **Leaving.** The terminals end first (`kill_all`), so followers hear each `exited` and `closed`
  as it happens; `end_namespace` then sends `closed` for anything still in the set (`Feed::farewell`)
  and the `namespace` event with the reason, then the status followers' last document, then closes.
  A follower of the set is told by that event, not `ERROR` `exiting`. Who gets the `ERROR` is every
  connection neither farewell says it told, the lists taken once (a connection that unfollowed
  between a check and the farewell would otherwise hear nothing), and a follow after the farewell
  answers an empty set and the `namespace` event.
- **Labels (1.13).** A terminal's label (`set_label`, `create`'s `label`) lives in its `TermInfo`,
  the `list` entry, so `list`, `terminals_follow` and the status document read the one copy.
  `Feed::labeled` sets it, writes the holder's copy (hold 2.5 `meta`) and queues `labeled` to the
  followers, all under the feed's lock: two clients racing to label a terminal end in one order in
  the brain, the holder and every follower, and a terminal not yet announced is told by its
  `created`. `server.rs` cleans the label (`g3d_wire::sanitize_label`: `HELLO.client`'s
  character rule, trimmed, 128 bytes) and runs it under `create_lock`, the lock `upgrade` sets
  `upgrading` under, answering `busy` once an upgrade has begun: the label the holder has when the
  handoff starts is the one the next brain is handed. Not an owner-thread op: nothing of the
  terminal's screen or PTY is involved, and the owner threads never read it.
- **Restarts.** Connections end at a restart (a crash takes them with the brain; an upgrade closes
  them with `ERROR` `restart`), so following does too, and a follower follows again on its new
  connection; the set the next brain answers is the truth. Handles are the holder's and survive, so
  a client keys its terminals by handle (or id) across the restart. Keeping followers across a
  restart would need the holder to keep connections and replay the closes the dead brain never
  told; nothing needs that while a fresh set answers the same question.

## Keys and paste (protocol 1.2)

Two kinds of client, two input shapes; not a dual path:

- **A client that is a terminal** (`g3d attach` in Ghostty, kitty, WezTerm, tmux) sends the bytes
  its own keyboard encoding made: `INPUT`. It shows the program's raw output, so it sees `CSI > 1 u`,
  `CSI > 4 ; 2 m`, DECCKM and mode 2004 as the program sets them and encodes keys and pastes to
  match. Shift+Enter in Claude Code through `g3d attach` works because Ghostty sends what the program
  asked for.
- **A client with keys and no terminal** (a GUI viewer, a browser page) can't know those
  modes when a key is pressed: its emulator learns them a hop and a frame later, and a mode
  read there is stale by the time the bytes land. It sends what it does know, the key event
  ([`key`](./PROTOCOL.md#key-12)) and the pasted text ([`paste`](./PROTOCOL.md#paste-12)), and termd
  encodes them on the terminal's owner thread, against the `Terminal` that has parsed every byte
  the program wrote before the key arrived.

Prior art: WezTerm's multiplexer protocol sends key events from the GUI to the mux server, which
encodes them against the remote pane's modes (`SendKeyDown`), not bytes; phux keeps key input
structured to its server for the same reason; xterm, Ghostty and kitty are the encoders a program
expects, and termd uses Ghostty's.

**Keys.** A key event carries W3C `KeyboardEvent` semantics (`code`, `key`, modifiers, the text it
typed, press/repeat/release), the model Ghostty's own apprts hand its core (`KeyEvent`: the
physical key, mods, consumed mods, UTF-8, the unshifted codepoint, src/input/key.zig) and whose
physical keys Ghostty names by W3C `code` values. termd builds libghostty's `KeyEvent` from it and
encodes it with libghostty's `KeyEncoder` after `set_options_from_terminal` (Kitty flags,
modifyOtherKeys 2, DECCKM, DECKPAM, 1035, 1036, DECBKM), in `crates/g3d-termd/src/keys.rs`. The
client resolves what its OS knows and termd doesn't: the layout, dead keys, the input method,
Option-as-character (all into `text`). termd derives what the W3C event leaves implicit: the
unshifted character (the client's `key` when it is unshifted, a shifted letter lowercased, else the
US layout's character for `code`, Ghostty's `Key.codepoint()` table) and the consumed modifiers
(Shift when it changed the text, Alt when it made another character and Option types characters).

**Option as Alt.** Ghostty's `macos-option-as-alt` decides whether a Mac's Option is Alt or a
character modifier; termd takes it per key event (`key.option_as_alt`, protocol 1.3), because a
browser's event already says which happened. `auto` (the default): an Alt held while the text is
another character than the key's own (`å` on A) typed that character, so the event encodes as
Ghostty's default (`false`); any other Alt (`g3d key alt+a`, a Linux browser, Alt on an arrow) is
Alt. `true` is Alt for every event, the key's own character in place of Option's (with Shift as a
US key has it, as Ghostty's macOS apprt translates the key without Option): Option+A is `ESC a`.
`false` is a character modifier for every event: even Alt+A types `a`. libghostty reads the option
only when it is built for macOS (key_encode.zig tests the target at compile time), so `keys.rs`
pins it true on every platform and makes `false` itself around the same encoder, the three places
it differs: no ESC prefix for Alt (mode 1036 off for that event), modifyOtherKeys 2 reading a
character key's modifiers without Alt (the event encoded without it, which changes nothing else on
the way there for a key with no PC-style sequence), and Kitty's associated text (flag 16) kept with
Alt held (`;` and the code points added to the encoder's `CSI … u`, as Ghostty writes them). For a
Mac browser's Option+A under `auto`:

| program's mode | bytes (Ghostty's default) | with `true` |
|---|---|---|
| legacy | `å` | `ESC a` |
| Kitty, flags 1 | `å` | `CSI 97;3u` |
| Kitty, flags 31 | `CSI 97;3;229u` | `CSI 97;3u` |
| modifyOtherKeys 2 | `å` | `CSI 27;3;97~` |

Ghostty's `left` and `right` are not carried: a browser's key event can't say which Option is
held (`KeyboardEvent.location` is set only on the modifier key's own event), and `auto` already
gives each event the meaning it had. A client sends the setting with every key, read as each key
is sent, and only to a brain that announces `option_as_alt`. `g3d key --option-as-alt
auto|true|false` sets it for a chord. A keypad digit `code` whose `key` is
a navigation key (NumLock off: `Numpad8` with `ArrowUp`) is the keypad's navigation key
(`numpad_up`), as Ghostty's apprt gives it from the keysym `KP_Up`: the cursor key's bytes, Kitty's
`KP_UP`, never the digit. What comes out is Ghostty's byte for byte, but for a program that asked
for **no keyboard mode** (no Kitty flags, no modifyOtherKeys 2), which gets xterm's bytes with
modifyOtherKeys off where Ghostty's legacy encoding would speak a protocol the program never
asked for: Enter with Shift, Ctrl or Super is `\r` (Ghostty's
function-key table sends `CSI 27;2;13~` for every modified Enter whatever modifyOtherKeys says,
which bash runs as `;2;13~` and python reads as junk), with Alt `ESC \r`; Ctrl+Shift+letter is the
letter's C0 byte (Ghostty: fixterms' `CSI 97;6u`); Ctrl+`[`, Ctrl+I and Ctrl+M are `ESC`, `TAB`, `CR`
(Ghostty leaves them to fixterms on purpose); Ctrl+Backspace is `^W`, readline's and zsh's word
rubout, as VS Code's terminal binds it (`deleteWordLeft`), since a browser keeps Ctrl+W for itself
(Ghostty: `^H`). libghostty has no getter for modifyOtherKeys, so `keys.rs` asks the encoder, set
from the terminal: Ctrl+P is `0x10` unless state 2 is on. The lock modifiers ride as Ghostty sends
them: its `KittyMods.fromInput` carries caps_lock and num_lock into the Kitty modifiers (bits 64 and
128 in the Kitty spec), so Shift+Enter with NumLock on is `CSI 13;130u` to a Kitty program from a
termd client as from Ghostty. PROTOCOL.md's table of keys is checked against the encoder by a unit test.

**Paste.** A paste is framed as Ghostty frames one, by libghostty's paste encoder (Ghostty's
`paste.zig`, `crates/g3d-termd/src/paste.rs`): bracketed in `ESC[200~`…`ESC[201~` when mode 2004 is
on, else each `\n` as `\r` (xterm); xterm's strip list (NUL, BS, ENQ, EOT, ESC, DEL and the tty's
control characters) made spaces in both, so pasted text can't close its bracket early or carry an
escape sequence. Text that could run commands (a line break without bracketed paste; the bracket end
with it) is refused with `unsafe_paste` unless `allow_unsafe`. Outside a bracket a `\r\n` is one
`\r` (WezTerm's `canonicalize_pasted_newlines`):
the encoder's `\n` → `\r` alone makes it `\r\r` (as xterm does), which runs an empty line after
each line of Windows-origin text; inside a bracket the text is the program's, as it came. The
refusal is Ghostty's `clipboard-paste-protection` rule (`isSafeWith`), with the confirmation left
to the client. `g3d paste` refuses it and says `--unsafe`; a GUI client whose paste is the person's
own paste chord in a focused terminal, with no confirmation dialog, may send `allow_unsafe` (as
xterm and WezTerm paste: the stripped bytes still protect the bracket). termd
installs no clipboard-read callback, so a program's Kitty paste events (mode 5522) are never
offered: a paste is text.

**A paste of any size (protocol 1.5).** A real terminal writes its clipboard through the PTY however
long it is, at the program's pace: xterm keeps what the PTY doesn't take and writes it as the PTY
drains, Ghostty queues it on its IO thread. termd does the same with a paste streamed in chunks
(`paste` with `more`, feature `paste_stream`), which keeps every frame small:

- **One paste, whatever its chunks.** The owner thread keeps one open paste per terminal (`Pasting`
  in owner.rs, `paste::Stream`): the framing decided once from the mode at the first chunk, the
  bracket's start before the first byte and its end after the last; the encoder runs per chunk, which
  is exact because it works byte by byte; a `\r` ending one chunk and a `\n` starting the next are
  one Enter; the unsafe rule is checked over the whole paste as it streams, the last five raw bytes
  carried across each boundary so a bracket end split between chunks is caught. A refused chunk
  writes nothing and ends the paste closed (the bracket's end written): nothing before it could run,
  by the rule, so it sits typed. Every way a paste can end early closes it the same way (its writer
  unsubscribes or disconnects, an upgrade cuts it, its writer goes quiet past the paste timeout), so
  a program is never left inside a bracket swallowing keys; only a brain crash mid-paste can't: the
  program stays inside the bracket, reading what is typed as pasted text (a shell's Enter doesn't
  run the line), until a later paste's end, and nothing reports it (a terminal emulator that crashes
  mid-paste hangs its shell up instead; termd keeps the shell, bracket and all).
- **Flow control.** A chunk's bytes join the input buffer when it has room (or is empty, for a chunk
  bigger than it), and only then is the chunk answered; the client sends the next chunk after the
  reply, so a program that stops reading holds the paste back at the client, never in termd, whose
  memory is the input buffer and one chunk. The connection doesn't wait for that reply (another
  request, a `kill` among them, goes on); a chunk sent before its predecessor's reply waits at the
  connection, one per terminal. This is the one reply that can arrive after a later request's.
- **Order.** Input from anyone (a key, `INPUT`, the mouse) reaching a terminal while its paste is open
  is held and follows the paste, as a key pressed during a paste follows it into the PTY; another
  writer's paste is `busy` until the open one ends.
- **A writer gone quiet.** Once termd has answered a chunk, the paste waits for its writer's next for
  `--paste-timeout-ms` (60 s; nginx's `client_body_timeout`, between two reads of a request body),
  then ends there, closed, and what was held behind it follows; the writer's later chunks are
  `paste_timeout` until its last. The status document shows the open paste (`terminals[].paste`,
  with `idle_since` while termd waits for the writer) and counts what waits behind it in
  `input_queued`.
- **Clients.** `g3d paste` streams stdin (or its argument) in 1 MiB chunks (`--chunk`, capped so a
  chunk of control characters fits `max_frame` as JSON) cut on character boundaries, each after the
  last one's reply. Any client streams the same way: one chunk in flight, never splitting a
  character. Input is at most once and a paste is one session's: a chunk that fails ends its paste
  (send the last chunk, empty, so termd stops refusing the rest), and a session that changes
  mid-paste (a brain restart) is sent none of the rest. A client that knows its paste's source went
  away (a closed window) ends the paste with what came, closed, rather than leaving it to the
  timeout. A brain without `paste_stream` gets each paste whole in one request, which `max_frame`
  bounds.

**Clients.** A client checks `key` and `paste` in the brain's `WELCOME.features` before using them
(PROTOCOL.md asks a client to check before using anything newer than 1.0): a brain from an earlier
build (a holder kept across `g3d upgrade`s) lacks them, and its version number alone can't tell. A
request over the brain's `max_frame` is refused unsent, since the daemon would end the connection
over it; a paste streams in chunks under it. A client that encodes its own keys (a terminal, a
script) sends `INPUT` instead. A client that sends a key's press also sends its release, to the
terminal that got the press (Kitty's event reporting reads releases).

## The mouse (protocol 1.4)

The pointer is the keyboard's case again: a GUI client has pointer events and no terminal that tracks
the program's mouse modes, so it sends what it knows, the event, and termd encodes it on the
terminal's owner thread against the `Terminal` that has parsed every mode change the program made
([`mouse`](./PROTOCOL.md#mouse-14)). A terminal attached with `g3d attach` encodes its own mouse and
sends `INPUT`.

**Encoding.** `crates/g3d-termd/src/mouse.rs` runs libghostty's mouse encoder (libghostty-rs
`mouse::Encoder`, Ghostty's src/input/mouse_encode.zig), set from the terminal
(`set_options_from_terminal`: the tracking 9/1000/1002/1003 and the format default/1005/1006/
1015/1016) and given the terminal's geometry (cols × rows of `cell_px`, no padding). It is
Ghostty's encoding byte for byte, and Ghostty's rules for what goes unreported: X10 hears presses of
the three buttons only, normal tracking no motion, button-event no motion without a button, the
default format nothing past cell 223, buttons 10 and 11 nothing. A move is reported once per cell
(the encoder's `track_last_cell`, Ghostty's `last_cell`), so a client that sends every pixel still
makes one report per cell. libghostty forgets that cell whenever its options or size are set, so
`mouse.rs` sets them only when the program's mouse modes (read as the eight DEC modes) or the
geometry change. The client says where the pointer is in cells, fractional (`col` 3.5 is the middle
of the fourth column), never in pixels: the pixel space SGR-pixels reports in is termd's own, the
`cell_px` that `CSI 14 t` and `CSI 16 t` answer with, which a client can't know. The position is
clamped to the screen's last pixel, so a drag that left the window goes on reporting its edge.

**The wheel.** A wheel notch is a `mouse` press of `wheel-up`/`-down`/`-left`/`-right` (buttons
64–67), never released. A program that doesn't hear the mouse gets Ghostty's alternate scroll
(`scrollCallback` in Surface.zig): on the alternate screen with mode 1007 on (its default), the
cursor keys `CSI A`/`CSI B` (`ESC O A`/`ESC O B` under DECCKM), so `less` and `man` scroll; on the
primary screen nothing, because there the client scrolls termd's scrollback (`view`). So a client
that draws moves its view on the primary screen, and on the alternate screen sends one `mouse`
wheel notch per line, at the pointer's cell (the screen's centre when it has none). It encodes no
mouse bytes of its own: termd's encoder is the one.

**Brains without it.** A client checks `mouse` in `WELCOME.features`, as it does `key` and
`paste`: a brain from before 1.4 has no `mouse` op. A client decides which gestures are the
program's (a press on a focused terminal whose program reports the mouse, with every move and
release of that gesture) and which are its own (Shift, as Ghostty's `mouse-shift-capture` default
keeps it, for selection). `g3d mouse <id> <action> <button> <col> <row> [--mods …]` sends one from
a shell.

Ghostty also lets a program take Shift back (XTSHIFTESCAPE, `CSI > 1 s`); libghostty keeps that
flag but its C API has no getter for it, so a client that keeps Shift for itself can't learn that
the program asked for it back.

## Several viewers, one size

A terminal's program has one size, however many clients look at it: one `TIOCSWINSZ`, and a
full-screen program lays itself out for exactly that many columns and rows. **The size stays put
until a viewer takes it on purpose** ("this is my screen now"): `take`, or a `subscribe` as `own`
(PROTOCOL.md). Nothing takes it for a viewer: there is no rule by which the last client to type,
or the smallest or largest window, sets the size (tmux's `window-size`, phux's smallest-wins),
because every resize reflows the program for everyone, and two people typing from two screens
would trade it back and forth. **Every other viewer scales**: it draws the owner's grid at
whatever cell size fits its own window, with bars where the shapes differ. A client that draws
from its own emulator can do that with what it is sent today (the `size` events, each `REPAINT`'s
size); a client that can't draw (`g3d attach` in a real terminal: raw bytes can be neither scaled
nor clipped) says so and offers `--take`, as below. Decided by the operator, 2026-11-27.

Protocol **1.9** builds on this rule with zero timers:

- **`if_vacant`** (`take_if_vacant`): `subscribe` (as `own`) and `take` check ownership before
  resizing and refuse with `owned` (`error.owner`) without touching the PTY size.
- **Timerless transient leases** (`transient_take`): `transient: true` records `pre_lease_size`
  and `prior_owner` (inherited across chained transient takes; cleared if that subscription ends so
  a later `attach` on the same connection is never reinstated) and returns a generation-scoped hex
  `lease` token. `release` restores `pre_lease_size` and reinstates `prior_owner` (with its
  original `want_flow`) in place; `unsubscribe` and connection EOF (`SIGKILL` / drop) restore
  immediately (0 ms) and leave an inert `last_lease` recall record for the same `generation`
  (invalidated by any explicit `take`, `subscribe` as `own`, `resize`, `release`, terminal close,
  or brain `upgrade`, where the cut restores `pre_lease_size` before encoding the unchanged
  `G3DBLOB1` handoff blob). Recall-only `take { transient: true, lease, recall: true }`
  (`lease_recall`) re-grants only when `lease` matches `last_lease` in the current generation and
  otherwise refuses `no_lease` without touching size, owner, or events. Promoting or reinstating a
  blocking owner (`make_owner` / `reinstate_owner`) calls `maybe_pause()` immediately so an outbound
  queue already past `block_high` pauses PTY reads at once.
- **`release`**: demotes any owner in place to `attach` (`lossy`), keeping the size for a durable
  owner unless `restore` is given.
- **`viewport`**: advisory per-subscriber `(cols, rows)` surfaced in `status`; never resizes.
- **`sync`**: an input-ordered barrier (`{handle}` → `{ok, seq}`) working on `mode: "none"` too,
  posted directly to the owner thread without blocking the connection's read loop (nor EOF
  detection), queued behind this connection's stalled `paste` chunk or held input in `p.held`
  (including the paster's own held input while its paste is open), and answering once that earlier
  input is queued to the terminal in order (or after its `EVENT` `error`).
- **Sanitized `HELLO.client`, `EVENT owner`, `EVENT writer`, and timerless `mouse_grab`**
  (`owner_meta`, `writer_meta`, `mouse_grab`): `HELLO.client` is sanitized once at handshake (C0/C1,
  DEL, Unicode bidi/format and line/paragraph separators stripped, clipped to 128 UTF-8 bytes on a
  char boundary). `WELCOME.conn` reports this connection's per-brain `ConnId` (`>= 1`, restarting on
  brain restart/upgrade), matching `OwnerInfo.conn` and `WriterInfo.conn`. Each terminal keeps a
  per-brain monotonic `owner_seq` starting at `1`, incremented once on every observable ownership
  transition before the reply (`subscribe`/`take`/`release`) or `EVENT owner` that reports it (not
  incremented on `send_state` subscribe/resync delivery, no-op self re-take, or `resize`), so
  clients with separate screen and input channels can order cross-channel ownership state by
  `(WELCOME.generation, owner_seq)`. `EVENT owner` is emitted on subscribe, lag resync, and every
  ownership transition strictly before `EVENT size`, carrying `reason: "upgrade"` only when
  `restore_lease_on_cut` ends a transient lease, and surfaced in `list` and `status`. `last_writer` updates on
  interactive writes (`INPUT` excluding focus-only `\x1b[I`/`\x1b[O`, `key`, `paste`, non-wheel
  `mouse` press; never daemon query replies or wheel), clears on `unsubscribe`/`Detach`/close, and
  emits edge-triggered `EVENT writer` (plus current state in `send_state`) with zero timers. Each
  subscription owns its own `Mouse` encoder (`last_cell`), and `mouse_grab` tracks `(conn,
  held_buttons, last_pos)` on non-wheel presses during mouse tracking — dropping other connections'
  `move`/`release` (`written: 0`), letting wheel pass through, synthesizing releases at `last_pos`
  on disconnect/unsubscribe/cut/takeover by another connection's press that writes bytes (accepting
  real and synthesized releases for held buttons even past `input_max`, bounded to one release per
  held button, and remembering cut-released buttons per button so the former grabber's stale moves/
  releases for those buttons are dropped `written: 0` until it presses each button again or
  releases it), clearing silently when mouse tracking is off after a read, and synthesizing +
  remembering on a mid-read reset (`DECRST` clearing the last active bit of the 4-bit
  `?9`/`?1000`/`?1002`/`?1003` mask, `XTRESTORE` `CSI ? Ps r`, or `RIS`) that leaves tracking on.
  A transient lease ended at an upgrade cut demotes the lessee with
  `EVENT role { role: "attach", reason: "upgrade" }`.

Protocol **1.10** adds three opt-in features for multi-viewer clients without changing any 1.9
client's wire stream:

- **Unified state stream (`state_table`, `subscribe { state_events: true }`):** each terminal keeps
  one per-brain monotonic (non-dense) `state_ver: u64` starting at `1` (kept alongside 1.9's
  `owner_seq`). Terminal-wide changes (`cols`/`rows`, `owner`, `last_writer`, `modes`, `title`,
  `pwd`, `exit`) bump `state_ver` and emit `EVENT state` (carrying `created_at` and a closed
  `reason` enum: `"upgrade"`, `"take"`, `"release"`, `"recall"`, `"exit"`) to every unsuspended
  opted-in subscriber strictly ahead of any `REPAINT` or `OUTPUT` at the new state; `you`-only
  changes (a subscriber's own `viewport`, `suspended`, or lease metadata) also bump `state_ver` but
  go only to that subscriber so idle siblings never wake. Opting into `state_events` replaces
  legacy `owner`, `role`, `size`, `writer`, `modes`, `title`, and `pwd` events on that handle while
  keeping `bell`, `lagged`, `exit` (with final `ver`), `closed` (with final `ver`), and `error`.
  Routine `EVENT state` frames are droppable under lag because resync restates at the current `ver`
  before `REPAINT`; initial, unsuspend, and resync `EVENT state` frames are `Keep` and excluded
  from the lossy droppable-byte check so an empty data queue always accepts a single large
  `history_rows` `REPAINT`.
- **Server-side suspension (`suspend`, `Op::Suspend` and `subscribe { suspended: true }`):**
  supports both per-handle suspension (`{ handle, suspended }`) and single-frame connection-wide
  suspension (`{ all: true, suspended }`), combined orthogonally (`handle_suspended ||
  conn_suspended`). While suspended, zero `OUTPUT`, `REPAINT`, `bell`, or routine `EVENT state`
  frames (including the subscriber's own `you` updates) are emitted — only `exit`, `closed`,
  `error`, `ERROR restart`/`exiting`, and replies to the subscriber's own ops go out — and
  `subscribe { suspended: true, state_events: true }` sends only one initial `Keep` `EVENT state`
  (with `you.suspended: true`) and no `REPAINT`. Any `history_rows` asked on suspended `subscribe`
  or `repaint` is remembered as the largest pending count per subscriber, applied to the live
  `REPAINT` on unsuspend, and cleared afterward. A suspended subscriber is treated as lossy (never
  pauses a `Flow::Block` PTY) while preserving its `role` and active `lease`. On unsuspend,
  `g3d-termd` emits one keep `EVENT state` at the current `ver` strictly ahead of a fresh `REPAINT`
  before any subsequent `OUTPUT`.
- **Identity-keyed close ring (`SubscribeReply.created_at`, `subscribe.last_created_at`, and
  `WireError.ended`):** the holder retains the last `--ended-ring` (default 256, max 32,768) closed
  terminals keyed by `(id, created_at)` across brain crashes, brain upgrades, and holder re-execs
  (hold 2.4, record 1.1; nothing persisted to disk; holder reaps overwrite any earlier brain
  `finish(None)` placeholder; against an older hold-2.3 holder the brain's ring does not survive a
  brain restart). `SubscribeReply.created_at` lets non-`state_events` viewers also detect when an
  `id` was replaced, while `subscribe { id, last_created_at }` hitting `no_terminal` attaches
  `WireError.ended` (`{ at_ms, exit? }`) only on an exact `(id, last_created_at)` match (omitted
  `last_created_at` receives plain `no_terminal`). Terminals restored from a pre-1.10 record with
  no `created_at` are assigned one at restore and persisted into the holder's terminal metadata.

Still deferred: size policies beside explicit take, and a rectangle of cells for a viewer that
can't draw (`cells`, not built).

## `g3d`: attach from any terminal

`g3d [--ns <ns> | --socket <path> | --fd <N>] attach <id> [--take [--restore] [--if-vacant]]` and `g3d watch <id>`:

- put the local tty in raw mode, `subscribe {mode: "raw", role: attach | own | watch}`,
  write the repaint, then the bytes; send stdin as `INPUT` (not for `watch`);
- remove query sequences from output before writing to the tty (PROTOCOL.md, "Terminal
  queries"). The filter lives in `g3d-wire` so every Rust client gets the same one:
  DA1/2/3, DSR/CPR, DECRQM, XTVERSION, the Kitty keyboard query, OSC 4/10/11/12 `?`
  queries, DECRQSS and XTGETTCAP;
- detach on `Ctrl-\ Ctrl-\` (configurable): abort any unfinished escape sequence (`CAN`, `ST`),
  end synchronized output (`CSI ? 2026 l`), leave the alternate screen, soft-reset, clear, and
  restore the tty;
- by default (`attach`), the terminal keeps its size (its owner's). If the local tty is smaller
  than the terminal, `g3d` says so on stderr before attaching (without sleeping) and queues the
  warning so `leave()` prints it again after cooked mode is restored (since the first `REPAINT`
  may cover it), suggesting `--take`. Raw bytes
  can't be clipped, so a smaller window shows broken wrapping. `--take` makes this tty
  the owner: its `SIGWINCH` resizes the terminal for everyone, and other viewers follow
  the `size` events. Two flags refine `--take` (either without `--take` is a CLI argument error,
  exit `2`):
  - `--restore` takes a protocol 1.9 transient lease (`transient: true`). On clean detach
    (`Ctrl-\ Ctrl-\`, stdin EOF, or `SIGTERM`), `g3d` holds its state lock across the write
    (`state` before `writer`, matching `SIGWINCH` so no resize can interleave after detach begins),
    sends `release` on the current connection, and waits strictly on events — the matching `REPLY`,
    EOF/error on that connection, or the output thread exiting/panicking (enforced by a drop guard,
    no timer; if the output thread is blocked on a flow-controlled stdout, the reply arrives once
    stdout drains). While waiting for the reply, `g3d` keeps reading stdin and listening for
    signals: if a daemon never answers on an open connection (or the output thread is blocked on
    stdout), a second `Ctrl-\ Ctrl-\`, stdin EOF, or a second `SIGTERM` ends the wait on that
    event. On `SIGHUP` (terminal gone), `g3d` exits through `leave()` without waiting for a reply
    (1.9 relies on connection EOF restore; the 1.8 fallback writes the restore resize first). Exit
    codes across every way a detach wait ends are consistent:

    | `--restore` mode | Detach outcome | Exit code |
    |---|---|---|
    | 1.9 transient lease | Confirmed (`ok`, `not_owner`, `busy`), including if confirmed just before a racing abort/`SIGHUP` | `0` |
    | 1.9 transient lease | Refused (`too_large`, etc.) | `1` |
    | 1.9 transient lease | Unconfirmed (drop/EOF, write error, output thread ended, 2nd chord, stdin EOF, 2nd `SIGTERM`, `SIGHUP`) — connection EOF restores | `0` |
    | 1.8 fallback `resize` | Confirmed (`ok`), including if confirmed just before a racing abort/`SIGHUP` | `0` |
    | 1.8 fallback `resize` | Refused, disconnected, write error, or unconfirmed (drop/EOF, output thread ended, 2nd chord, stdin EOF, 2nd `SIGTERM`, `SIGHUP` after sending resize) | `1` |

    On `SIGKILL` or a dropped connection, termd's immediate 1.9 EOF restore handles restoration
    with nothing to do client-side; against a 1.8 daemon (without `transient_take`/`release`),
    `g3d` falls back to reading the pre-take size via `list` and sending `resize` back on clean
    detach only;
  - `--if-vacant` passes `if_vacant: true`. When another client owns the terminal, `g3d` prints
    the owner info from `code::OWNED` (`client`, `conn`, `transient`/`durable`) and exits `4`
    without resizing or entering raw mode. Against a 1.8 daemon (without `take_if_vacant`), `g3d`
    says `--if-vacant` requires protocol 1.9 and exits `2` rather than silently taking.
  A later version can draw a clipped or letterboxed view by running
  its own libghostty terminal and rendering it.
- ride a restart of termd's engine by the client rule ([Riding a restart](#riding-a-restart-clients)),
  as `g3d status --follow` does: on `ERROR restart` or a dropped
  connection, reconnect (`start::reconnect` in the `g3d` crate, the one implementation), check the
  instance, `subscribe` again by id with the same role (`--take` takes the size again; a transient
  lease recalls with its stored `lease` token when `WELCOME.generation` is unchanged, or keeps
  `attach` without resizing and queues a lease-ended notice when the generation changed or when
  termd demotes it at an upgrade cut via `EVENT role { role: "attach", reason: "upgrade" }` —
  staying attached across both planned upgrades and failed upgrades instead of exiting `3`, and
  printing the queued notice on stderr only after leaving raw mode at exit so it never garbles the
  live screen), and let the
  `REPAINT` redraw. Keys typed meanwhile are dropped. On `ERROR exiting` (on the live connection
  or during reconnect), the namespace is leaving on purpose, so `attach` and `watch` exit `0` at
  once with one exiting message and no further reconnect (`g3d status --follow` does the same).
  They also exit `0` on clean detach (`Ctrl-\ Ctrl-\`, EOF, `SIGTERM`, `SIGHUP`, `watch` `Ctrl-C`)
  and when the terminal ends (`closed`, or `no_terminal` after a restart, `[<id> exited]`), all
  routing through `leave()` (serialized via `LEAVING`: restores tty attributes first with
  `tcsetattr(..., TCSANOW)` so a blocked stdout never stalls exit, writes `RESET` and notices only
  via `try_lock` so `leave()` never waits on the output thread, and sets a stdout-leaving flag so
  the output thread never writes after `RESET`; stdout write errors go through `leave()`, and a
  panic hook installed while attached takes `LEAVING`, restores under the same non-blocking rules,
  prints queued notices, chains to the default hook, and exits `101`);
  `attach --take`
  exits `3` when demoted because another client took ownership (`[another client took <id>; attach
  again]`), `4` when `--take --if-vacant` is refused because another client owns the terminal, `2`
  on invalid command-line arguments (or an option unsupported by an older daemon), `75`
  (`EX_TEMPFAIL`) when invoked with `--fd` and the connection is lost after reaching Live
  (`ERROR restart` or abrupt EOF, reset, or broken pipe after `WELCOME` and `subscribe` /
  `status_follow` succeeded), `76` (`EX_PROTOCOL`) when invoked with `--fd` and the connection
  fails before reaching Live (during `HELLO`/`WELCOME`, pre-subscribe `list`, `subscribe`,
  `status_follow`, or any one-shot `--fd` request), and `1` on
  connection, daemon, or I/O
  errors (including when no engine answers within `--reconnect-window`, 30 s,
  `G3D_RECONNECT_WINDOW`);
- **`g3d --fd <N>`** takes an already-connected `SOCK_STREAM` file descriptor (`>= 3`, mutually
  exclusive with `--ns` and `--socket`, ignoring `$G3D_TERMD_SOCKET`). The caller owns any
  transport preamble before `HELLO` (for example a stream proxy's `{"ok":true}\n` line) and clears
  `FD_CLOEXEC` before `exec`; `g3d` verifies the descriptor is an open non-listening `SOCK_STREAM`
  socket, re-enables `FD_CLOEXEC`, sets blocking I/O, skips local socket-directory and peer-UID
  checks (the caller already established and authenticated the stream), and starts directly at
  `HELLO`. `g3d --fd <N> new` uses the given stream without starting a local daemon; `g3d --fd <N>
  upgrade` refuses with exit `2` (use `--ns` or `--socket`). Because the caller owns redialing for
  `--fd`, `ERROR restart` or an abrupt stream drop (EOF, `ECONNRESET`, `EPIPE`) prints
  `(connection lost; the caller may reconnect)` and exits **`75`** (`EX_TEMPFAIL`, after restoring
  raw tty and printing queued notices in `attach`/`watch`) when the session had already reached Live
  (`WELCOME` plus `subscribe` or `status_follow` ok), or **`76`** (`EX_PROTOCOL`) when it failed
  before reaching Live (or on any one-shot `--fd` command). Keeping `75` for post-Live loss ensures
  older callers that only redial on `75` keep riding remote termd upgrades and mid-session drops
  (they treat `76` as final without redialing, which is safe because pre-Live failures are real
  setup errors). Clean detach, `closed`, and `ERROR exiting` still exit `0`, invalid descriptors,
  `brain_failed`, and other errors still exit `1`, demotion exits `3`, `--if-vacant` owned exits
  `4`, and panics exit `101`. **`g3d capabilities [--json]`** prints this `g3d` binary's client
  capabilities (`fd`, `fd_live_exit`, `if_vacant`, `rename`, `restore`, plus `version` and `proto` with
  `--json`) without touching any socket or tty so wrappers can probe support explicitly;
- `g3d ls`, `g3d new <id> [--label L] -- cmd...`, `g3d kill <id>`, `g3d stop` are thin wrappers over
  the ops; `g3d ls` and `g3d status` show a terminal as `id (label)` when it has one;
- `g3d rename [<id>] <label>` and `g3d rename [<id>] --clear` send `set_label` (1.13) and print the
  label as termd kept it. Without an id it labels its own terminal, `$G3D_TERMD_ID`, but only when
  it found its daemon through `$G3D_TERMD_SOCKET` (no `--ns`, `--socket` or `--fd`): an agent names
  itself with `g3d rename "<what I do>"`;
- `g3d send <id> [text]` types bytes as given (stdin when no text: tmux's `send-keys -l`),
  `g3d key <id> <chord>...` presses keys (`shift+enter`, `ctrl+c`, `alt+left`, `F5`, `a`; Ghostty's
  keybind syntax: `shift`, `ctrl`/`control`, `alt`/`opt`/`option`, `super`/`cmd`/`command`, `+`
  alone the plus key; a chord stands for a US keyboard, so `shift+1` is `!`) through the `key` op,
  and `g3d paste <id> [text]` (stdin when no text) pastes through the `paste` op, refusing what
  could run commands unless `--unsafe`. Each takes an input-only subscription (`mode: "none"`,
  `attach`) and ends with `unsubscribe`, whose reply means termd took the input (an `error` event
  about it arrives first, and `g3d` exits 1 with it).

Run inside a tmux pane, `g3d attach` gives tmux users tmux back with no tmux server of
ours.

## Build and vendoring

- `libghostty-vt` comes from libghostty-rs by git rev (`cd4d497e`, which pins Ghostty
  `vt-1.0.1`) until a 1.0-based crates.io release exists.
- The Ghostty source and its dependencies come from the **release tarballs**
  (`libghostty-vt-1.0.1.tar.gz` and `-deps.tar.gz` from release.files.ghostty.org),
  never a git fetch at build time. Zig 0.17.x is required (libghostty's
  `minimum_zig_version` is 0.17.0; any 0.17 patch works, 0.16 and 0.18 don't); the host's
  (x86_64/aarch64 Linux, arm64/x86_64 macOS) comes from ziglang.org. `.cargo/config.toml`
  points `GHOSTTY_SOURCE_DIR`, `GHOSTTY_ZIG_SYSTEM_DIR` and `ZIG` at `vendor/` with
  `relative = true`, so no tracked file holds an absolute path (a `ZIG` in the environment
  wins).
- **`git clone && make` needs no setup step.** `make` fills `vendor/`
  before every build (`crates/xtask/src/vendor.rs`; `make vendor` does only that):
  - `vendor/` (gitignored) is the checkout's own: real directories `ghostty/`,
    `ghostty-deps/`, `zig/`, and `.pins` (the pinned versions and SHA-256s it was unpacked
    from, written last). When `.pins` matches the code's pins it returns at once,
    needing no network; a changed pin unpacks `vendor/` anew. A `vendor/` that is a symlink
    (the old `termd-vendor.sh DIR` layout) stops it, saying to remove the link.
  - The downloads live once per user, in `$XDG_CACHE_HOME/termd/vendor/` (unset:
    `$HOME/Library/Caches` on macOS, `$HOME/.cache` elsewhere), under `libghostty-vt-<version>/` and
    `zig-<version>/` (about 65 MB for one host). A new checkout or worktree fills from it with
    no download (about 2 s); the network is needed once per user and pin (about 25 s).
  - **Every file is checked each time it is unpacked**, from the cache or fresh: its pinned
    SHA-256 (Zig's from ziglang.org's `index.json`), then its minisign signature (Ghostty's
    and Zig's published keys), whose trusted comment must name the file. A failure unpacks
    nothing, removes the bad cached copy, and names the URL, the expected hash and how to
    retry (run `make` again).
  - **The verifier is ours, built with the workspace**: `crates/xtask`, on the
    `minisign-verify` crate (no dependencies; pinned in `Cargo.lock`). Rust is what termd
    builds with, so the signature check needs nothing installed and runs the same on every
    host. The other options were worse: requiring `minisign`/`rsign2` is a setup step on every
    machine (neither ships with Linux or macOS), and checking the SHA-256 pins alone when no
    minisign is found makes the check depend on what happens to be installed. The pin is the
    strong check for a known file (it is what the signature was checked against when it was
    pinned); the signature makes a wrong pin, or a pin bump, fail on the publisher's key.
  - Bumping a pin: set the version and SHA-256s in `crates/xtask/src/vendor.rs` (Zig's from
    `index.json`; the signatures are then checked on the first fetch). libghostty-vt-sys's
    build script reruns on its env (the `vendor/` paths), not on the files under them, so a
    libghostty-vt bump comes with libghostty-rs's rev (`Cargo.toml`), which rebuilds it.
- Linux amd64/arm64: native, or arm64 cross-built with cargo-zigbuild and that Zig (proven below).
- macOS: built on the Mac. termd is unix-only: there is no Windows build (no PTYs).
- Builds are capped (`CARGO_BUILD_JOBS=8`) and `target/` is gitignored.
- `libghostty-vt-sys` builds `ReleaseFast` in every profile (`[profile.dev.package]`): its
  Debug mode parses a flood slowly enough to stall the daemon's own tests.
- **What `make` builds**: `g3d-termd` and `g3d`, natively, installed into `G3D_BIN_DIR`
  (`$HOME/.local/bin` by default). Cross-building is not wired into the Makefile. Proven by hand on
  2026-11-12: `aarch64-unknown-linux-musl` through cargo-zigbuild and the vendored Zig built
  libghostty itself in about 90 s, and the arm64 daemon, run under qemu-aarch64, created a
  terminal, answered `list` and `capture` (styles intact) and stopped cleanly. TODO, in order:
  1. linux-arm64 on real hardware (and a glibc build if a target needs one), and a `make` target
     for it;
  2. macOS darwin-amd64 (darwin-arm64 is done: built natively on an Apple Silicon Mac, every gate;
     MACOS.md): an Intel Mac, or rustup's `x86_64-apple-darwin` target on an arm64 one;
  3. release binaries per platform.

### Not built: prebuilt libghostty

A build could need only Rust, no Zig and no libghostty source, by linking a pinned prebuilt
`libghostty-vt.a` per platform. What it would take:

- **The artifacts.** Per platform (x86_64/aarch64 Linux, arm64 macOS; x86_64 macOS if wanted):
  `libghostty-vt.a` (about 22 MB on linux-amd64), its headers (`include/ghostty/vt.h` and
  the rest) and its `.pc` file, built by `zig build` from the verified tarballs with exactly
  the options the build script passes today (`ReleaseFast`, the `kitty-graphics` feature, the
  baseline CPU: a native-CPU archive would not run on another machine). Built on each
  platform (an Apple Silicon Mac for macOS) or cross-built with Zig, and published as release assets.
- **Trust.** Their SHA-256s pinned in `crates/xtask/src/vendor.rs` beside today's, and a
  signature from a key of ours (minisign; `crates/xtask` checks it). Zig builds are
  close to reproducible, so anyone could rebuild one from the tarballs and compare.
- **Linking it.** libghostty-vt-sys builds from source whenever `GHOSTTY_SOURCE_DIR` is set,
  and otherwise, with its `pkg-config` feature, links an installed library found by
  pkg-config. So: drop the `GHOSTTY_*`/`ZIG` lines from `.cargo/config.toml`, enable
  `libghostty-vt-sys/pkg-config` (a direct dependency, for feature unification), and point
  `PKG_CONFIG_PATH` at `vendor/prebuilt/lib/pkgconfig`. But pkg-config itself doesn't ship
  with macOS, so that trades Zig for pkg-config; the clean form is a lib-dir override in
  libghostty-vt-sys's build script (an env naming the archive and include dirs), upstream or
  in a fork pinned by rev.
- **Keeping it honest.** A pin bump means rebuilding and re-signing every platform's archive,
  and the source build stays the way to make them, so `vendor/` with Zig remains for whoever
  builds a release. The gain: a cold build skips libghostty's Zig build (most of today's
  90 s) and the 55 MB Zig download per user.

## Workspace layout

```
Cargo.toml              workspace: members crates/*, shared versions, libghostty pin
Makefile                `make`: build g3d-termd + g3d, install into G3D_BIN_DIR
docs/                   PROTOCOL.md, DESIGN.md, MACOS.md, CHECKS.md
crates/
  g3d-wire/             the protocol: frame codec, op/event types, the query filter.
                        No I/O, no libghostty. Packed-cell types would join it.
  g3d-hold/             the holder: PTY fds, spawning, reaping, the fd store, brain
                        supervision. rustix, libc, g3d-wire's frame codec, serde_json.
  g3d-termd/            the binary: holder entry (g3d-hold), and the brain (owner
                        threads, libghostty, the socket server, status)
  g3d/                  the client library and binary: attach, watch, ls, new, send, key,
                        paste, mouse, capture, kill, status, upgrade, stop
  xtask/                what `make` runs: vendor/ (libghostty-vt + Zig, verified), the release
                        build and install, the third-party notices
```

Clients in other repositories depend on `g3d` and `g3d-wire` by git rev. A packed-cells encoder
would go in `g3d-termd` and its types in `g3d-wire`.

## S1 gates

Every test runs its own daemon on a socket under its scratch directory, and kills it
(and every child) on success or failure. Heavy runs go one at a time.

- **`g3d-wire`:** round-trip every frame type; decode the hex examples in PROTOCOL.md
  byte for byte. The examples are the test vectors.
- **termd unit:**
  - create/list/kill;
  - `if_exists`;
  - a subscribe cut mid-escape-sequence (the continuation case);
  - a repaint replayed into a fresh libghostty terminal equals termd's active area,
    cursor and modes, primary and alternate;
  - resize ordering (no byte after the `size` event's `seq` was produced at the old size). As
    built: a resize reads the PTY first, until it is empty or 256 KiB have come
    (`PRE_RESIZE_MAX`). It was "until it is empty" alone, and a program that writes as fast as it
    is read never empties it: takes from a wedged owner of a `yes` read 1 KiB to 22.8 MB ahead of
    their resize (24 takes, three runs of the gate), by how the reader and the writer happened
    to be scheduled, all of it queued for the subscribers whatever their limits (a blocking
    owner's is 1 MiB) and the terminal answering nothing else meanwhile; where the reader is
    the slower of the two it would not have ended. With the bound: 1 KiB to 263,070 B;
  - each query answered exactly once;
  - `view` across new output;
  - lossy lag → one `lagged` + repaint + state; stalled subscribers under an event flood
    (BEL and title) keep the daemon small and the terminal's pace;
  - `take` from a wedged blocking owner frees the program;
  - a late subscriber gets `modes` and the title;
  - blocking owner → no gap in `seq`;
  - a child that ignores `SIGHUP`;
  - a panic in one owner thread leaves the others running.
- **Flood:** `seq 1 300000` in N terminals: every line arrives at the owner (no `seq`
  gaps), and daemon RSS stays under a stated ceiling.
- **Lifecycle:**
  - a client that disconnects leaves its terminals running, and a new subscriber's repaint
    brings each screen back;
  - termd killed: clients see nothing listening, and the next create starts a fresh daemon;
  - idle exit;
  - the lock refuses a second daemon.
- **`g3d attach`** in a real terminal against a shell and vim: no stray query replies
  typed into the shell, detach restores the tty, `--take` resizes the terminal for everyone.

## termd-ready gates

Each runs its own namespace under a scratch directory with `env_source = "daemon"` (never the
desktop session's environment) and kills every process it started, holder first-to-last, on
success or failure. Kills target pids, never `pkill` patterns, which would match a person's
holder.

- **Brain crash under load.** `SIGKILL` the brain while N terminals flood: no shell dies; each
  screen returns from its snapshot; `seq` never repeats; the unseen byte count equals the
  high-water mark minus the snapshot's `seq`; every subscriber reconnects and repaints; a listing
  meanwhile is an error, never an empty list.
- **Crash loop.** A brain that exits at start: 5 starts in 10 s, then `brain_failed` answers,
  the shells alive; `SIGHUP` retries at once.
- **Watchdog.** A brain that stops answering the holder is aborted and restarted.
- **Upgrade.** `g3d upgrade` under a flood loses no byte (each subscriber's stream across the
  restart, repaint included, equals a fresh terminal fed the same bytes) and `seq` continues
  exactly; a candidate that fails to decode, or never reports ready, leaves the old brain serving
  with its connections open. Across engines (a fixture pair), the VT handoff reproduces the
  screen.
- **Records.** Every fixture of the handoff and holder records decodes; a torn, truncated or foreign
  record is refused; `--check-holder-record` refuses another format major and the holder stays.
- **Holder upgrade** (`tests/holder.rs`). `g3d upgrade --holder` under a flood loses no byte and every
  terminal comes back exact; the holder's pid and every shell's pid, parent and tty are unchanged and
  no shell gets `SIGHUP`; `g3d attach` and `watch` ride it; candidates that exit, hang or read
  another record major leave the holder and brain serving with every connection; repeated upgrades
  keep the holder's fds and RSS flat; in a systemd service the trees survive it.
- **Holder death.** `SIGKILL` the holder: every shell gets `SIGHUP`, the brain exits, clients see
  nothing listening; and nothing of any terminal survives, a program that
  ignores `SIGHUP` and `SIGTERM` and one that left the session included (cgroup mode), a program in
  its own process group ignoring both (session mode, ended by the brain).
- **Environment.** A child's environment: scrubbed names absent, reserved names refused at
  `create`, `PWD` = `cwd`, the default cwd is home, the default program the passwd shell with
  argv0 `-<basename>` (a `$SHELL` naming another shell is ignored), `LANG=C.UTF-8` under an empty
  caller environment and an existing non-UTF-8 `LANG` left alone, `TERM_PROGRAM=g3d-termd` with a
  starter's `TERM_PROGRAM=Apple_Terminal` and `TERM_SESSION_ID` gone,
  `IUTF8` set, ignored signals reset (a holder with `SIGINT` ignored still gives its shell a
  working Ctrl-C), the soft fd limit restored. A caller's odd environment (a stale `DISPLAY`, a
  fake `REX_SESSION`, a custom `FOO`) arrives but its markers; with `--clean` the session's fresh
  `DISPLAY` wins; a stripped creator (a service's case) gets the session's handles; `g3d env` tags
  each source. With a user manager present, the session source is read per `create` (a value
  changed with `systemctl --user set-environment` reaches the next terminal, not a running one).
  Built as `tests/env.rs` and `crates/g3d/tests/attach.rs`; the per-create read is driven through
  a file standing in for the manager (a test hook), so no test changes the person's session. The
  macOS lookup (`launchctl getenv`) and the Rex case on a Mac are the macOS agent's to prove.
- **Process trees** (`tests/trees.rs`; Linux cgroup mode when a user manager answers). A close ends
  the whole tree and reports each step; `stop` ends every tree and what an ended terminal left
  running, which the status listed meanwhile; the status counts each tree; a foreground daemon says
  why it keeps sessions and still ends whole sessions.
- **Status.** The document's shape against a golden file (keys and types); a quiet daemon sends
  only keepalives; a flood pushes at the interval with live rates; 100 followers get one
  serialization per tick.
- **Keys and paste** (`tests/keys.rs`, `src/keys.rs`, `crates/g3d/tests/input.rs`). A program
  that sets a mode and prints every byte it reads in hex: Shift+Enter is `CSI 13;2u` after
  `CSI > 1 u` and `\r` without it (Ctrl+Enter too; Ctrl+Shift+A `0x01`, Ctrl+Backspace `^W`, a
  NumLock-off keypad 8 `CSI A` and keypad `.` `CSI 3~`); Ctrl+P is `CSI 27;5;112~` under
  modifyOtherKeys 2; ArrowUp is `ESC O A` under DECCKM; a paste is bracketed exactly when mode 2004
  is on, a line break without it is refused (`unsafe_paste`) and with `allow_unsafe` arrives as
  `\r`, a `\r\n` as one `\r` (inside a bracket, as it came), and a pasted `ESC [201~` arrives as
  ` [201~` inside one bracket; `key` and `paste` need a writing subscription. PROTOCOL.md's key
  table equals the encoder's output. Option+A (`å`, Alt) is Ghostty's default in legacy, Kitty
  1, Kitty 31 and modifyOtherKeys 2 under `option_as_alt` auto and `false`, Alt+A with text `a` is
  Alt in all four under auto, and `true` makes Option+A Alt+A (unit tests); over the socket a
  modifyOtherKeys program reads `å` for auto and `false` and `CSI 27;3;97~` for `true`.
  `g3d send`/`key`/`paste` against a private daemon (`key --option-as-alt false alt+a` types
  `a`). A paste of any size (`tests/paste.rs`, `src/paste.rs`, `crates/g3d/tests/input.rs`): 64 MiB through `g3d paste` into `cat > file` arrives byte for byte,
  bracketed and not; a streamed paste is one bracket; a bracket end split across two chunks is
  refused and the bracket closed, and the paste's later chunks write nothing; a `\r\n` split across
  chunks is one Enter and a key typed meanwhile follows the paste; a paste whose writer
  unsubscribes is closed, and another writer's is `busy` meanwhile; a program that stops reading
  holds the paste back at the client (a chunk's reply waits once the input buffer is full, the
  brain's RSS stays within the buffer and a chunk) and loses nothing once it reads.

## Risks

- **One holder, one blast radius.** A libghostty abort now ends only the brain; the
  shells survive and their screens come back from snapshots. The holder's death still
  ends every shell in the namespace, and now every tree with them, which is why it parses no
  output, runs as its own service and changes only by a validated re-exec ([If the holder
  dies](#if-the-holder-dies)). It is no longer small (3.7k lines): every line of it can end every
  shell, so it grows only by what has to outlive a brain.
- **A holder and a brain killed together** in session mode (no service manager: macOS, a
  container) leave their session trees running: nothing termd's is left to end them.
- **A failed resume after the final check** (the new binary read the record, then dies on the same
  bytes in `--holder-resume`) ends every shell: there is no image to go back to. The check is the
  guard: it is the same decoder on the same record, with the same flags.
- **Crash restore loses up to one snapshot interval of parsed output** (2 s by default),
  counted and reported. A restored terminal whose snapshot came from another engine version
  starts blank and relies on the program's redraw.
- **Resize clearing prompt lines.** zmx found that libghostty's resize clears prompt
  lines in anticipation of the shell's redraw, and turns that off in its Zig code. That
  switch isn't in the C API. termd feeds the shell's redraw into the same terminal, so
  it should converge, but a resize at a live prompt (with shell integration markers) is still to
  be compared against a client's emulator.
- **Query filter coverage.** A tty client's terminal can answer a query the filter
  missed. Running vim, a shell and Claude Code under `g3d attach` by hand and watching for
  stray input is the check.
- **libghostty-rs is pre-1.0** ("bindings expected to move with the pinned Ghostty
  source"). The pin holds it still. A bump is a deliberate change with the full gate
  suite.
- **Emulator fidelity is not gated here.** termd's raw output is the program's bytes, and its
  repaint was compared with xterm's screen for 29 vt conformance snippets (28 equal; invalid UTF-8
  differs by design) by its first client's check, which did not come to this repository.
- **Snapshot format instability** limits an upgrade across libghostty versions to the VT
  repaint (exact screen, styled-text history) and a crash restore across versions to a blank
  screen plus the redraw nudge.
