# Checks

Every check runs from the repository root. The full gate, in order:

```
cargo run -p xtask -- check        # fmt, clippy x2, doc-refs, cargo test (--clean adds git check)
G3D_BIN_DIR=$PWD/bin make          # a release build, installed into ./bin (not your PATH)
```

`make check` invokes `cargo run -q --locked -p xtask -- check`, which runs in order:

1. `cargo fmt --check`
2. `cargo clippy --workspace --all-targets -- -D warnings`
3. `cargo clippy --workspace --all-targets --features g3d-termd/test-hooks -- -D warnings`
4. `xtask doc-refs` (verifies backticked repo paths in `README.md`, `AGENTS.md`, and `docs/*.md`,
   `docs/PROTOCOL.md` `ENGINE`/`PROTO` parity, and verbatim embedded NOTICE/licence files)
5. `cargo test --workspace --features g3d-termd/test-hooks` (defaulting `RUST_TEST_THREADS=4` when unset)

Additional `xtask` verification tools:

- `cargo run -p xtask -- doc-refs` — run the documentation and embedded NOTICE audit standalone.
- `cargo run -p xtask -- bench [--save FILE] [--compare BASELINE]` — run `g3d-vt` `baseline_bench`,
  `g3d-termd` `bench_extract_cells`, and release binary size measurements, failing loud on any
  steady-state VT allocation (`allocs/MB > 0`) or binary growth past `--max-binary-growth-pct`.
- `cargo run -p xtask -- verify-deep --seeds N` — run `g3d-vt`'s release `frozen_goldens` fuzz
  suites (snapshot restore, `format_rows` VT repaint, and `resize_tracking_rows` anchors) with
  `G3D_VT_FUZZ_SEEDS=N`.

A test daemon never shares a namespace or socket with a live
one: each test starts its own on a private socket under `CARGO_TARGET_TMPDIR`. A daemon you start
by hand for a test gets a scratch directory and namespace of its own:
`G3D_TERMD_DIR=/tmp/<short> g3d-termd --ns <name> …` (or `g3d --ns <name> …` with the same
`G3D_TERMD_DIR`). Keep the socket path under 100 bytes (`g3d-termd` refuses a longer one at start,
since macOS caps a Unix socket path at 104), which is why it is `/tmp/<short>` and not a deep
temporary directory.

## What `cargo test` covers

- **`cargo test --workspace --features g3d-termd/test-hooks`** — the Rust side (the daemon's test
  hooks exist only in a `test-hooks` build, so a release binary has none; without the feature the
  daemon's test binaries fail loud saying so): `glyph-unicode` checks UCD 15.1.0 table sorting,
  Hangul syllable partitions, and UAX #29 grapheme break rules; `g3d-vt` runs pure-Rust VT core
  unit tests (`parser`, `osc`, `sgr`, `modes`, `charsets`, `tabstops`, `cell_width`, `page`,
  `screen`, `terminal`, including DECRQSS security/selectors, geometric hyperlink GC, and reflow),
  a 53-case pure-Rust frozen-golden suite (`tests/frozen_goldens.rs`, covering all 29 `vt-conf` +
  10 `wall-replay` fixtures, curated op-family/query/SGR/OSC8/Unicode/DL streams, multi-step
  resize/reflow sequences, 7-byte chunked feeding, VT formatter replay, and binary snapshot
  roundtrips — certified 0-mismatch against `libghostty-vt 1.0.1` prior to Zig removal),
  and a thread-local `CountingAlloc` steady-state parse/alloc/reflow baseline
  (`tests/baseline_bench.rs`, asserting `Cell == 8 B`, `RowMeta == 16 B`, zero steady-state
  allocations across `plain`/`sgr`/`redraw`/`unicode`/`wrapflood` at both `sb=0` and full-ring
  `sb=500`, and 5k-line history heap `<= 1,100 B/row`); `g3d-wire` decodes and re-encodes
  PROTOCOL.md's hex examples byte for byte (read straight out of the spec), filters terminal
  queries split at every byte, measures a reply as the JSON it is sent as, and finds every error
  code it names in PROTOCOL.md's table for the way that code is sent; `g3d-hold`'s units (no fd of the holder's reaches a program, with
  close-on-exec or without; a shared-memory object reads back what was written); the daemon tests
  each on a private socket (`CARGO_TARGET_TMPDIR`; process state and RSS read with `ps`, so they
  measure on macOS too):
  repaints replayed into a fresh `g3d-vt` viewer equal the live screen (primary and alternate, modes,
  cursor, title; and after a stream cut mid-CSI, mid-OSC, mid-DCS, or inside an open DEC 2026
  synchronized-update frame), one `INPUT` of 256 KiB reaching a raw program whole (past the kernel's PTY input
  queue), a subscribe cut mid-escape-sequence, the resize event's exact seq, queries
  answered once, `view` anchoring, history rows, a lossy subscriber resynced (one `lagged`, its
  repaint, the state), two stalled clients beside a BEL+title flood (daemon RSS bounded, the
  terminal keeps its pace), `take` freeing a wedged blocking owner (and the frame order of `take`
  and subscribe-as-own; a `take` with a size from one reading the old size's bytes before the
  `size` event, and no more than 256 KiB of them when the program is a `yes`: eight takes, each
  measured from where the wedged terminal stood; protocol 1.9 `if_vacant` checked pre-resize
  returning `owned` + `error.owner`, timerless transient leases with immediate `release` /
  `unsubscribe` / `SIGKILL`-EOF / `upgrade`-cut restore and `prior_owner` `want_flow`
  reinstatement, same-generation `last_lease` recall (including recall-only `lease_recall`
  `take { transient: true, lease, recall: true }` returning `no_lease` without touching size/owner/
  events on mismatch, invalidation, release, or generation change) and invalidation by explicit `take` /
  `subscribe` as `own` / `resize` / `release` / close / `upgrade`, chained transients, `too_large`
  restore failure and `restore_failed` in `status.errors`, advisory `viewport` in `status`, `sync`
  ordered behind `INPUT` errors, own stalled streaming paste and another writer's open streaming
  paste without blocking the connection or EOF restore, sanitized `HELLO.client` (controls/bidi/
  128-byte char boundary), `EVENT owner` on subscribe/resync/every transition strictly before `size`
  and in `list`/`status`, `WELCOME.conn` matching `OwnerInfo.conn` and `WriterInfo.conn`,
  per-terminal monotonic `owner_seq` (starting at 1 per brain, incrementing once per observable
  ownership transition before replies and `EVENT owner`, matching across reply and event, unchanged
  on `send_state`/self re-take/`resize`, resetting alongside `WELCOME.conn` on `upgrade`, plus
  `reason: "upgrade"` on cut `EVENT owner`), edge-triggered `EVENT writer` + `status.last_writer` excluding focus-only
  reports, wheel and daemon query replies, timerless `mouse_grab` with per-connection `last_cell`
  and synthesized releases on EOF/`SIGKILL`/takeover/cut — including failed and successful
  upgrades with a grab held, per-button `cut_released` across a failed upgrade, level-switch
  `?1000l` under `?1002` + `XTRESTORE` safety, tracking off+on in a single read (plus a fixed-seed
  50k-case differential fuzz of `MouseResetScanner` against `g3d_vt::Terminal::is_mouse_tracking`,
  covering non-ground `0x9B` CSI and `0xA0..=0xFF` high bytes inside CSI params), real and
  synthesized releases accepted past `input_max`, and `EVENT role { role: "attach", reason: "upgrade" }` on cut — and 1.8 client compatibility), a late subscriber told `modes` and the title, a blocking owner and
  a 4-terminal `seq 1 300000` flood with no seq gaps under an RSS ceiling (the brain's), a
  HUP-ignoring child, a panicking owner thread, the namespace lock, idle exit (also with an
  unwritable log), stop, a daemonized
  log rotating with the brain following it, a styled capture over `max_frame` as JSON refused
  `too_large` with the connection kept, a resize the emulator refuses failing `resize`, `take`
  and subscribe-as-own with nothing changed, `resize`'s frames ahead of its reply, a bell before
  the first subscriber not kept for it, a daemon started at a low open-file limit holding more
  terminals than that limit (the holder and the brain each logging the raise, a program keeping
  the starter's limit), a `create` that fails after its program started leaving no program, a brain
  at a lowered hard open-file limit refusing a `create` at each distance from it (no descriptor for
  the PTY the holder hands back, then none for the owner's wake) with the same brain serving and no
  program left (the hold link's own reader in a full table: `g3d-hold`'s `link::tests`, in a child
  process; the same module fuzzes the reader with seeded streams of lying headers and noise: an
  error or a message, never a panic), a holder past half a lowered open-file limit (thirty
  terminals, two saved screens each) handing them all to the brain after a SIGKILLed one, a brain
  at its limit answering a hundred connections `ERROR` `no_descriptors` (none dropped, none left
  waiting) and four thousand more while six terminals save a screen every 5 ms, a namespace under
  a limit of 96 refused its sixteenth terminal `too_many` with the arithmetic and all fifteen
  taken back by the brain after a SIGKILLed one, a
  namespace that leaves (`stop`, `SIGTERM`) telling every connection `ERROR` `exiting` and a status
  follower in its last document, each saying which it was (`daemon.exit_reason`, the same word in
  the `ERROR`'s message), `stop` telling them as its reply goes out (the best of three runs under
  100 ms: a sleep's 200 ms fails all three) and an asker that follows hearing it in its last
  document, a `create` refused `busy` for as long as a `stop` is ending a program that ignores
  `SIGHUP`, input
  refused `input_full` (a `key` in its reply, an `INPUT` by its event) never counted in `in_bps`,
  idle `mode: none` and post-`WELCOME` connections not holding up an `upgrade` cut (completing well
  under 900 ms while still delivering buffered `ERROR restart`), a half-closed leaving connection
  draining its queued frames intact across an `upgrade` cut, a user `kill` racing an `upgrade` cut
  deferring `finish` (and the killing backstop past `kill_grace + 3 s`) until `Resume` while keeping
  exact exit status across an aborted brain upgrade whether reaped during validation or after abort,
  single-signal `kill` delivery (one `SIGHUP` per process for a
  single fg process, a two-process fg group, and a background pgrp stray; single `SIGTERM` step for
  `kill --signal TERM` with zero `SIGHUP`s; post-`HUP` shutdown output drained and captured while
  the PTY master stays open until exit; the holder keeping its master dup until reap with zero extra
  kernel `SIGHUP`s on namespace end, brain crash mid-kill, completed upgrade mid-kill, `Owner::abandon`,
  and brain `release` before reap, plus unread-master draining (>64 KiB post-signal flood exiting
  cleanly without `SIGKILL` on namespace end, brain crash mid-kill, and `Owner::abandon`), early
  pre-`terms_done` `exited` replay in `hold::tests`, and `g3d-hold`'s `tree::tests` dispatch units), and a
  full-buffer stuck viewer
  tripping the 1 s no-progress backstop and logged with its `conn` id and sanitized `HELLO.client`; the holder and
  brain (`tests/restart.rs`): a brain SIGKILLed under a flood (shells and handles kept, a quiet
  screen back exactly, the flood's history whole up to the snapshot and from the high-water mark,
  the gap exactly the reported unseen bytes), `upgrade` under a flood (all 300000 lines in the
  history across it, screens identical, ERROR restart at the exact cut), failed upgrades leaving
  the brain serving, a candidate dying after the commit (the next brain restores from the
  handoff, logged as that), a VT handoff across engines, a crash loop to `brain_failed` (a client
  that writes `HELLO` late still reads the `ERROR`, never `EPIPE`) and back on SIGHUP (the episode
  in `last_start.failed_at` and a `brain_failed` error), a terminal restored from a snapshot saving
  a new one while quiet (the next crash restores it exact), the watchdog, the holder's death hanging every shell up; the blob format's fixtures;
  process trees (`tests/trees.rs`; the cgroup half under the systemd user manager, which it asks
  read-only whether it answers: a close ends a tree whose members ignore `SIGHUP` and `SIGTERM`, one
  `setsid`'d away, with the three steps in `daemon.closes` and a `killed` error; the holder
  `SIGKILL`ed leaving nothing of it; `stop` ending the trees and a `nohup` job an ended terminal
  left, listed meanwhile in `daemon.leftovers`; the session half on a foreground daemon: a close,
  `stop` and the holder's death each ending a session whose job has its own process group; a
  close's report naming the program its first signal ended, a stopped job continued and ended by
  `SIGHUP` with no `SIGKILL`, and a `nohup` leftover keeping an idle namespace until it ends);
  the holder's re-exec (`tests/holder.rs`: `upgrade --holder` under a 300000-line flood with no
  byte lost, every terminal exact and the shells' pid, parent and tty unchanged, no `SIGHUP`;
  candidates that exit or hang, and one reading only the next record major, leaving the holder,
  brain and connection serving; six re-execs with the holder's fds and RSS flat; in a systemd
  service, the holder's leaf and a tree kept and a close after it ending the tree; `SIGTERM` in the
  commit's drain ending the namespace with no re-exec, and in the final record's check aborting
  the upgrade and ending it at once); `g3d-hold`'s
  units (the holder record round-trips and refuses a torn, short or foreign one;
  `tests/fixtures/holder-record-v1.bin` and `tests/fixtures/holder-record-v1_1.bin` decode; a full
  `ENDED_RING_MAX` (32,768) hold `welcome` fits inside `DEFAULT_MAX_FRAME`; `/proc/<pid>/stat` names
  with parentheses);
  the environment (`src/env.rs` unit tests, and `tests/env.rs`: a daemon started from a stripped
  environment with a stale `DISPLAY`, Terminal.app's and tmux's identity, a parent shell's state,
  `SIGINT` ignored, a low fd limit, a Claude Code shell's, atuin's, a unit's and launchd's variables
  and a scratch `HOME`; its programs' environ, argv and cwd (`tests/common/procinfo.rs`: `/proc` on
  Linux, `KERN_PROCARGS2` and `proc_pidinfo` on macOS, which withholds a platform binary's
  environment, so the program is the test binary itself), the signal masks and fd limit the
  program reports itself (`probe`: macOS can't show them from outside), and the `env` op's tags
  match the policy: a no-caller base of only the allowlisted names, each from the session source
  else the starter's value for that name (an app's `XPC_*` never), the account and `PATH` from the
  fill, a set non-UTF-8 locale kept and named in the status document, the passwd shell as
  `-<name>`, home, the locale filled only when none is set, reserved names, a malformed `env_base`
  and bad cwds refused, a caller's odd environment (stale `DISPLAY`, `REX_SESSION`, `FOO`) as the
  base minus its markers beside a no-caller terminal's fresh session `DISPLAY`, a stripped creator
  getting the session's handles, `termd.toml`'s `pass`/`drop`/`set`, a bad file failing creates
  naming its line and the status saying so, the session source re-read per create (a file standing
  in for the platform's source), and the real source beating a stale starter when one answers (the
  systemd user manager; on macOS launchd in a GUI session: its agent socket, `TMPDIR` and the
  `AppleLocale` locale, skipped outside one));
  the status document (`tests/status.rs`: its keys and types against
  `tests/fixtures/status-shape.json`, and PROTOCOL.md's example parsed field for field in
  `g3d-wire`; `status_follow`'s throttling — at once, then on change no sooner than the interval,
  quiet between keepalives, every interval while output flows, a rate crossing zero, one burst of
  output one change (not a window of them); a status-only follower doesn't hold an idle daemon and
  gets its `exiting` document (`exit_reason` `idle`; an ordinary document has no such key), by which time the socket is gone and a new daemon can take the name; `stop`'s last document; a
  crash and an upgrade counted in the next brain's document; no document sent for gauges alone
  (six bursts of fifty lines, every document differing from the one before it in more than the
  sampled numbers); `saved_seq` staying at the screen the
  holder keeps while a test hook leaves the holder no descriptor for a newer one, an `unsaved`
  error naming the terminal, and a crash then losing exactly `seq − saved_seq`; subscription state,
  `flow`, `last_writer`, and paste state published ahead of replies across subscribe, viewport,
  take, release, view, resize, key, mouse, paste, unsafe-paste error, and unsubscribe while a test
  hook parks the owner before the trailing publish, with reply-before-event/repaint/sync wire order
  kept for view, take, release, key, mouse, paste, `pump_paste`, paste-writer unsubscribe, upgrade
  cut with an active lease and open paste, and a second subscriber);
  the set of terminals followed (`tests/terminals_follow.rs`, and PROTOCOL.md's examples parsed
  field for field in `g3d-wire`: the set is `list`'s, then `created` with the entry, before the
  creator's own `create` reply, and nothing for a failed create; `exited` (code, signal) then
  `closed` for a program that exits and for `kill`, `closed` after the terminal has left `list`;
  `terminals_unfollow` and following again; `stop` and the holder's `SIGTERM` as every terminal
  closed, then the `namespace` event with its reason, then the end, no `ERROR`, and a connection
  that follows the status document too getting the event before its last document; a follower
  only doesn't hold an idle daemon and hears it leave; a follower stuck behind a flood on its own
  connection past `--terminals-follow-queue` hearing `terminals_lagged` and nothing more until it
  follows again; creates in a tight loop, half of them exiting at once, while three followers join:
  each knows each terminal once, nothing before it knows it, one `closed` each; after a crash and an
  upgrade, following again on the new connection finds every terminal at its handle);
  terminal labels (`tests/label.rs`, `feed.rs` and `g3d-wire` unit tests, PROTOCOL.md's 1.13
  examples parsed field for field: set, changed, cleared, cleaned and clipped, in `list`, the status
  document and a fresh `terminals_follow` set; `create`'s `label` and `adopt` keeping the live one's;
  `labeled` told once per change, before the setter's own reply, nothing for the same label again;
  kept across a brain crash, an upgrade and a holder upgrade, a clear kept too; under a hold-2.3
  holder, the brain's only, said in the log, gone after a crash; `busy` during an upgrade's cut in
  `tests/daemon.rs`);
  packed cell streaming and ack/pace pacing (protocol 1.11/1.12/1.14/1.15/1.16, `src/cells.rs` and
  `src/owner.rs` unit tests for `PaceBucket`, `validate_pace_hz`, and `AtomicU32` sliding-window
  accumulation, `g3d-wire` `PROTOCOL.md` `CELLS`/`FRAME_ACK`/`set_pace` hex vectors & JSON examples,
  and `tests/cells.rs`: subscribe/state/CELLS
  ordering, `HAS_SCROLL` in-place edit preservation, rich styles/wide CJK/ZWJ clusters/OSC 8
  hyperlinks/OSC 4/10/12 colors/DECSCNM/extended `Modes`, `repaint`/`view`/input-snap/`resize`/
  `suspend`, lossy lag recovery (both event-only lag at `cells_inflight_window == 0` reporting
  `dropped == 0` / `"0 B skipped"` and queued `CELLS (FULL)` drop via owner resizes with zero new
  PTY bytes reporting `dropped > 0`, plus resync `FULL` resetting `W = 3` and consuming 1 slot),
  oversized `CELLS` drop + shrink recovery, write-only OSC 52 clipboard; and 1.15/1.16 IO
  sliding-window `FRAME_ACK` (`0x04`, `W = 3`) + leading-edge `pace_hz` token bucket + `Op::SetPace`
  — idle keystroke and rapid 3-update burst sending at 0 ms without waiting for `FRAME_ACK`, 4th
  un-acked update pausing at `cells_inflight_window == 0`, `FRAME_ACK(2)` replenishing 2 slots,
  `FRAME_ACK(10)` and a 10,000-frame `FRAME_ACK` burst saturating at `W = 3`, quiet `FRAME_ACK`
  preserving open slots, forced `FULL`s (`repaint`, `resize`, `unsuspend`, `view` back to live, lag
  resync) bypassing waits and consuming 1 slot, repeated `FULL | VIEW` replies and no-op `view`
  preserving `cells_inflight_window`, `EVENT` frames never held at `cells_inflight_window == 0`,
  sustained output with ample `FRAME_ACK` coalescing at `pace_hz` (both deterministic virtual clock
  and real `Owner::run` `poll()` folding of `cells_pace_due`), dynamic `Op::SetPace` (per-handle
  and `all: true`, refilling at old rate before applying new rate), `Op::Suspend` stopping frames
  (`0 Hz`), discarding stale pre-suspend/while-suspended `FRAME_ACK`, and unsuspend restoring fresh
  `CELLS (FULL)` + full window and burst, invalid `pace_hz` (`0` directing to `suspend`, `1001`)
  and invalid `SetPace` targeting rejected `bad_request`, fast and slow viewers sharing one per-row
  generation `CellsTracker` without clearing each other's dirty rows across edits/scrolls/alt-screen
  round trips/cancelling metadata (including three subscribers at distinct and shared baselines
  served in one `Owner::flush_cells` pass on `DECSET 2026` release and on forced exit), final screen
  flush before `exit`/`closed` at `cells_inflight_window == 0` + `pace_tokens == 0.0` and under open
  `DECSET 2026` (asserting `SYNC_ACTIVE == 0` and `USES_SYNC == 1`), daemon-side `DECSET 2026` hold
  until `?2026l` (with timeout disabled under `test-hooks` to eliminate wall-clock races) plus
  safety timeout bound clearing `SYNC_ACTIVE` to `0` and staying sticky until `?2026l`, per-episode
  `USES_SYNC` (`0x80`) set only on a subscriber's live frame after a `DECSET 2026` open (including
  single-chunk `?2026h...?2026l`, scanner unit tests covering split chunks/multi-param/24-param
  cap/non-private/OSC/DCS, `0` on subsequent plain deltas/repaints/`VIEW`s so client clear backoff
  is never re-latched, `1` again on the next `?2026h` episode, and per-subscriber independence for
  fast vs slow viewers), explicit `flow: "block"` refused `bad_request` and stalled `Role::Own`
  cells subscriber overflowing >400 KiB of state events past `--block-high` dropping lossily without
  pausing PTY reads, pre-1.14 `mode: "cells"` refused `unsupported` while `[1, 14]` cells and
  `raw`/`none` remain allowed, malformed `FRAME_ACK` payload `ERROR bad_frame` and valid `FRAME_ACK`
  on non-cells/unknown handles ignored, FIFO-barrier proofs that `Owner::run` flushes a mid-burst
  `FRAME_ACK` between PTY reads, never swallows an ack absorbed ahead of an excluded command
  (`Subscribe`, R1), and consumes a prior ack on a resizing excluded command (`Subscribe` with size,
  N1), and flood convergence);
  keys and paste (`src/keys.rs` unit tests and `tests/keys.rs`: a program that sets a keyboard or
  paste mode and prints what it reads in hex gets Shift+Enter as `CSI 13;2u` under Kitty flags and
  `\r` without (xterm's legacy chords: Ctrl+Enter `\r`, Ctrl+Shift+A `0x01`, Ctrl+Backspace `^W`;
  a NumLock-off keypad key navigates), modifyOtherKeys and DECCKM honoured, a paste bracketed
  exactly under mode 2004, a line break without it refused unless `allow_unsafe`, a `\r\n` one
  `\r` outside a bracket, a pasted `ESC [201~` unable to close the bracket; PROTOCOL.md's key table
  equal to the encoder's output);
  a paste of any size (`src/paste.rs` unit tests and `tests/paste.rs`: chunks of one paste are one
  bracket, a bracket end split across chunks refused with the bracket closed and the rest of the
  paste writing nothing, a split `\r\n` one Enter, a key typed meanwhile after the paste, a paste
  whose writer unsubscribes closed and another writer's `busy`, a program that stops reading
  holding the paste back at the client with the brain's RSS bounded and nothing lost once it reads,
  a writer gone quiet ended at the paste timeout with the held key following and the open paste in
  the status document);
  `g3d send`/`key`/`paste` against a private daemon, and 64 MiB through `g3d paste` into
  `cat > file` byte for byte, bracketed and not, and `g3d new --label`, `g3d rename` (by id, `--clear`,
  and from inside a terminal by `$G3D_TERMD_ID`) shown in `g3d ls` and `g3d status`
  (`crates/g3d/tests/input.rs`);
  and `g3d attach`/`watch`/`--take` driven through a real PTY (repaint, typing, no query reaching
  the outer terminal, detach; `ERROR exiting` on a live connection and on redial after a drop
  ending `attach`, `watch` and `status --follow` cleanly with exit 0 and no reconnect loop, plus a
  real-daemon `stop` ending `attach` via `closed`; ownership demotion exiting 3 vs clean detach 0;
  `--take --restore` clean detach `release` waiting event-driven (no timer) for its reply, EOF, or
  output-thread exit/panic (`OutputExitGuard`), with a second `Ctrl-\ Ctrl-\`, stdin EOF, or second
  `SIGTERM` aborting a hung wait (consistent exit codes: confirmed always 0 even against a racing
  abort/`SIGHUP`; unconfirmed 0 on 1.9, 1 on 1.8 across 2nd chord, stdin EOF, 2nd `SIGTERM`, and
  `SIGHUP` after sending resize-back), blocked FIFO stdout under `yes` never stopping double-`SIGTERM`
  or `SIGHUP` exit (non-blocking `try_lock` in `leave()` + no output after `RESET`), deterministic
  `EPIPE` stdout write error (shutdown `UnixStream::pair`), panics on main or background thread exiting `101` via panic hook,
  small-tty attach warning without sleeping and reprinting via `leave()` after exit,
  `SIGTERM` and `SIGHUP` all exiting through `leave()` with cooked mode restored and queued notices
  printed, `SIGWINCH` vs 1.8 fallback detach lock serialization (holding `state` across `writer`),
  and `SIGKILL` immediate EOF restore of size and prior owner, `--take --if-vacant` exit 4 with
  owner info vs taking when vacant, `--restore`/`--if-vacant` argument errors and 1.8 daemon
  fallbacks (including non-zero exit when fallback restore resize drops or is refused),
  same-generation reconnect `lease` recall, generation-change and planned + failed `g3d upgrade`
  under `--take --restore` staying attached without exiting 3 with lease-ended notices queued
  until leaving raw mode at exit;
  both riding an upgrade, a holder's upgrade and a brain crash; `g3d --fd <N>` (CLI validation and
  `upgrade` refusal exit `2`, closed/pipe/datagram/listening fds exit `1`, `Client::from_fd`
  `FD_CLOEXEC` + stdio rejection unit test, `new`/`ls`/`attach`/`attach --take --restore` over a
  proxied stream after consuming a `{"ok":true}\n` preamble while ignoring `$G3D_TERMD_SOCKET`,
  exit `75` (`EX_TEMPFAIL`) with cooked tty restoration and `(connection lost; the caller may reconnect)` wording on real brain `ERROR restart` and abrupt
  EOF after reaching Live (`WELCOME` + `subscribe`/`status_follow` ok, including before `REPAINT`/`Event::Status`) for `attach`, `watch`, and `status --follow --json`,
  exit `76` (`EX_PROTOCOL`) on `ERROR restart` or abrupt EOF before Live (`HELLO`, 1.8 fallback `list`, `subscribe`, `status_follow`, and one-shot `ls`),
  exit `0` on `Event::Closed` and `ERROR exiting` (before or after Live), exit `4` on `owned`, exit `1` on `ERROR brain_failed` and `no_terminal`,
  and `g3d capabilities [--json]` without daemon/socket contact); `g3d
  upgrade --holder` failing at once, saying so, when the namespace ends in its commit), protocol
  1.10 (`tests/protocol_1_10.rs` and unit tests: `state_ver` monotonic ordering and `EVENT state`
  strictly ahead of `REPAINT`/`OUTPUT` across subscribe, resize (`EVENT state` → `REPAINT` →
  `REPLY`), PTY output, and lag resync; `Keep` initial/unsuspend/resync `EVENT state` excluded
  from the lossy droppable-byte check so large `history_rows` repaints deliver with zero `lagged`
  under small `--lossy-queue` and immediate `suspend { all: true }` under backpressure never drops
  initial `EVENT state`; A1 `you`-only scoping with zero sibling wake-ups and private `you.lease`;
  A2 replacement of legacy `owner`/`role`/`size`/`writer`/`modes`/`title`/`pwd` events while
  keeping `bell`/`lagged`/`exit(ver)`/`closed(ver)`/`error` and leaving 1.9 clients unchanged;
  `Op::Suspend` per-handle and connection-wide `all: true` combined orthogonally, `subscribe
  { suspended: true }` single initial `EVENT state` with no `REPAINT`, largest pending
  `history_rows` preserved from suspended `subscribe`/`repaint` and cleared on unsuspend,
  zero-frame deferral under floods while keeping role/lease and never pausing `Flow::Block` PTY
  reads, keep `EVENT state` before `REPAINT` on unsuspend, and legacy (non-`state_events`)
  `Raw`/`None` suspend and unsuspend sequences; `SubscribeReply.created_at` for both 1.10 and
  legacy subscribers; holder-retained bounded `ended` close ring clamped to 32,768 and keyed by
  `(id, created_at)` for natural exits, kills, id reuse, ring eviction, authoritative holder
  `exited` overwriting brain `finish(None)` placeholders, survival across brain crash, brain
  upgrade, and holder re-exec, pre-1.10 missing `created_at` assignment and persistence at restore,
  and brain-only upgrade over a simulated 1.9 / hold-2.3 holder), `g3d new` sending its
  environment as the base (a stale `DISPLAY` and `FOO` arrive, `REX_SESSION` doesn't; `-e`;
  `--clean` taking the session's fresh `DISPLAY`; `-e NAME` with a non-UTF-8 value refused; a
  `PATH` holding `.` finding a program in the caller's directory) and `g3d env`'s tags, and the
  socket path the
  same from `env -i` as from a desktop environment. Cap the build: `CARGO_BUILD_JOBS=8` (`.cargo/config.toml`).
  One file there is a measurement, not a gate, and runs only by name (`tests/shared_socket.rs`): how
  long a quiet terminal's frame waits behind N `yes` floods that share its connection, at a set
  reading pace, beside the same terminal on a connection of its own. It prints a table and takes
  every core for about two minutes, so run it on a quiet machine:
  `cargo test --features g3d-termd/test-hooks -p g3d-termd --test shared_socket -- --ignored --nocapture`.
  ```
  cargo test --workspace --features g3d-termd/test-hooks
  ```
