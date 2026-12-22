# The termd wire, version 1.16

`g3d-termd` keeps terminals alive: it owns each terminal's pseudo-terminal (PTY), its
process and a libghostty-vt emulator holding the terminal's screen and scrollback.
Clients connect over a Unix socket to create terminals, type into them and watch them.
`g3d attach` is one client, a program built on the `g3d` crates is another, and anything you
write from this page is a third. This page is the whole contract. If the daemon and this page
disagree, the daemon has a bug.

The protocol is public and versioned. Nothing in it is specific to any one client.

Version 1.1 is the first release. What is marked **(1.1)** is new in it: the restarts
(`WELCOME.instance`, `generation` and `holder`, `ERROR` `restart` and `brain_failed`, the `busy`
code, `upgrade` with its `upgrade_failed` event), `create`'s environment, `env_base`, defaults and
reply fields, the `env` op, and the status document (`status`, `status_follow`, `status_unfollow`,
the `status` event). What is marked **(1.2)** is new in 1.2: key events and paste (`key`, `paste`,
the features of the same names, the `unsafe_paste` code). What is marked **(1.3)** is new in 1.3:
`key`'s `option_as_alt` and the feature of the same name. What is marked **(1.4)** is new in 1.4:
pointer events (`mouse` and the feature of the same name). What is marked **(1.5)** is new in 1.5:
a paste of any size, streamed in chunks (`paste`'s `more`, the feature `paste_stream`), process
trees (what a `kill` ends and the status document reports), and `upgrade`'s `holder`. What is
marked **(1.6)** is new in 1.6: a namespace that leaves on purpose says so (`ERROR` `exiting`) and
why (`daemon.exit_reason`), and a daemon at its open-file limit says so (`ERROR`
`no_descriptors`, the `too_many` code). What is marked **(1.7)** is new in 1.7: `capture`'s
`"grid"` format, the cells as data (the feature `capture_grid`). What is marked **(1.8)** is new
in 1.8: the set of terminals followed as events (`terminals_follow`, `terminals_unfollow`, the
`terminal`, `terminals_lagged` and `namespace` events, the feature `terminals_follow`). What is
marked **(1.9)** is new in 1.9: vacant-only ownership checks (`if_vacant` on `subscribe` and
`take`, the `owned` code, feature `take_if_vacant`), timerless transient leases (`transient` and
`lease` on `subscribe` and `take`, feature `transient_take`; recall-only `recall` on `take`,
code `no_lease`, feature `lease_recall`), releasing ownership in place
(`release`, feature `release`), advisory subscriber viewports (`viewport`, feature `viewport`),
input-ordered barriers (`sync`, feature `sync`), sanitized `HELLO.client`, live owner metadata and
`owner` events (`owner_meta`), per-connection `WELCOME.conn`, per-terminal monotonic `owner_seq`
(and cut `reason: "upgrade"` on `EVENT owner`), edge-triggered `writer` events and `last_writer`
(`writer_meta`), and timerless `mouse_grab` with per-connection `last_cell` (`mouse_grab`). What
is marked **(1.10)** is new in 1.10: atomic per-terminal `EVENT state` snapshots ordered by a
non-dense monotonic `state_ver` (`subscribe.state_events`, feature `state_table`, with final `ver`
on `exit` and `closed`), per-handle / connection-wide delivery suspension (`suspend`,
`subscribe.suspended`, feature `suspend`), and identity-keyed offline close reporting
(`subscribe.last_created_at` and `error.ended` on `no_terminal`, backed by a bounded in-memory
holder close ring). What is marked **(1.11)** is new in 1.11: binary cell-delta streaming
(`subscribe.mode = "cells"`, `CELLS` frame `0x86`, feature `cells`) and optional exact
`Modes` fields (`mouse_tracking`, `mouse_format`, `kitty_keyboard`). What is marked **(1.12)** is
new in 1.12: write-only clipboard events for `mode: "cells"` subscribers (`EVENT clipboard`,
feature `clipboard`), plus cross-OS suppression of legacy `Meta`/`Super`+`<char>` text in `key`.
What is marked **(1.13)** is new in 1.13: a terminal's label, the display name people and agents
give it apart from its fixed `id` and its program's `title` (`set_label`, `create`'s `label`, `label`
in `list`, the status document and `terminals_follow`, the `labeled` change, feature `label`).
What is marked **(1.14)** is new in 1.14: client-driven frame-ack pacing for `mode: "cells"`
(`FRAME_ACK` frame `0x04`, named `CREDIT` in 1.14–1.15, 0/1 slot per cells subscription,
latest-wins flow refusing `flow: "block"`,
per-subscriber delta baselines from one change record, daemon-side `DECSET 2026` hold bounded to
1 s, and `unsupported` refusal for pre-1.14 `mode: "cells"` subscribes).
What is marked **(1.15)** is new in 1.15: IO-level sliding-window `FRAME_ACK` (`W = 3`, up to three
unacknowledged live `CELLS` frames in flight), leading-edge per-subscription `pace_hz` token-bucket
pacing (`subscribe.pace_hz` `1..=1000`, default `60`, burst `3.0`, zero idle wakeups), and
dynamic rate updates (`set_pace`, feature `pace`), keeping the `[1, 14]` minimum handshake gate for
zero-downtime daemon-first rollout.
What is marked **(1.16)** is new in 1.16: renames frame `0x04` from `CREDIT` to `FRAME_ACK`
(`u16 count >= 1`, bit-identical on the wire) and aligns sliding-window naming on
`CELLS_INFLIGHT_WINDOW` (`W = 3`) across the fleet protocol specs and Rust crates, keeping the
`[1, 14]` minimum handshake gate for zero-downtime compatibility with 1.15 peers.
The daemon speaks all of 1.16 and announces `proto` `[1, 16]`.

## At a glance

- A Unix stream socket. Every message is a **frame**: a 12-byte little-endian header,
  then a payload.
- **Control** frames (handshake, requests, replies, events) carry one UTF-8 JSON
  object. **Data** frames (input, frame_ack, output, repaint, cells) carry raw bytes behind a small fixed
  binary prefix. Bytes are never base64'd or JSON-escaped.
- A connection says `HELLO`, gets `WELCOME`, then sends `REQUEST`s. Each request gets
  exactly one `REPLY`, matched by `req`.
- To see a terminal you **subscribe**. The daemon answers with a `REPAINT` that redraws
  the current screen, then streams the terminal's PTY output byte for byte.
- termd answers the program's terminal queries (device attributes, cursor position,
  colours) itself, exactly once. Clients must never forward their own emulator's
  answers.
- One subscriber at a time **owns** a terminal's size. Everyone else sees the size the
  owner picked.
- Input is either the bytes a keyboard or mouse already encoded (`INPUT`, what a real terminal
  attached to termd sends) or a key event, pasted text and a pointer event that termd encodes for
  the program's live modes ([`key`](#key-12), [`paste`](#paste-12), [`mouse`](#mouse-14)), for a
  client that has keys and a pointer but no terminal of its own to encode them, such as a
  browser. (1.2, 1.4)
- The daemon can restart its engine without ending any terminal. Connections close and clients
  reconnect ([Restarts](#restarts-11)). (1.1)
- One request follows the daemon's whole state as a document pushed on change
  ([`status_follow`](#status_follow-status_unfollow-11)). (1.1)
- One request follows the set of terminals: the set, then an event as each terminal is created,
  exits and closes, with no interval ([`terminals_follow`](#terminals_follow-terminals_unfollow-18)).
  (1.8)

## Transport

The daemon listens on a Unix stream socket (`SOCK_STREAM`). A **namespace** is an
independent daemon with its own terminals (`default` unless you pick another; tests and
clients that must not share one use their own). A namespace's socket is `termd-<namespace>.sock` in the
first of these directories that applies:

1. `$G3D_TERMD_DIR`, when set and not empty;
2. `/run/user/<uid>/g3d`, when `/run/user/<uid>` (logind's per-user runtime directory, with the
   numeric user id) is a directory the user owns that group and others can't access;
3. `/tmp/g3d-<uid>` otherwise (always on macOS).

Only the uid decides between 2 and 3: neither `$XDG_RUNTIME_DIR` nor `$TMPDIR` is consulted,
because a client started from a stripped environment (`env -i`, cron, a service manager) must
find the socket a desktop shell's client finds, and different runtimes resolve an unset
`$TMPDIR` differently.

A namespace's name is 1 to 64 bytes of `[A-Za-z0-9._-]`. A daemon can also serve an
explicit socket path instead (`g3d-termd --socket <path>`); it then has no namespace.

If nothing listens there, a client that wants a daemon starts one:
`g3d-termd --ns <namespace> --daemon` (or `--socket <path> --daemon`) detaches into the
background and serves until it has had no terminals, no leftovers (what ended terminals left
running) and no connections (other than followers of the status document or (1.8) of the set of
terminals) for 5 minutes. Then
retry the connection for a few seconds. (1.1) The process that listens is the namespace's
holder, which keeps the terminals alive across restarts of the daemon's engine; see
[Restarts](#restarts-11). Starting a second daemon on a socket that already
has one fails and leaves the first serving, so two clients racing to start one are safe.

The socket's directory is mode `0700` and the socket `0600`; the daemon refuses to serve from a
directory another user owns or that group or others can write. The daemon checks the
peer's uid (`SO_PEERCRED` on Linux, `getpeereid` elsewhere) and closes connections from
any other user. There is no other authentication: anyone who can open the socket can
run commands as its owner.

## Frames

Every frame, in both directions:

```
offset  size  field
0       4     len       u32 LE  number of bytes AFTER this field (8 + payload length)
4       1     type      u8      frame type (table below)
5       1     flags     u8      0 in 1.0; send 0, ignore on receipt
6       2     reserved  u16 LE  0; send 0, ignore on receipt
8       4     stream    u32 LE  terminal handle, or 0 for the connection itself
12      len-8 payload
```

In short: `u32 len · u8 type · u8 flags · u16 reserved · u32 streamId · payload`. The type
numbers below belong to this socket only.

- `len` is at least 8. The largest payload is 16 MiB (16,777,216 bytes) unless
  `WELCOME.max_frame` says otherwise. A larger frame is a protocol error: the daemon answers
  `ERROR too_large` and closes the connection, every subscription on it with it. So a client
  measures a request before it sends one and refuses it itself (`g3d` says
  `too_large`, naming `max_frame`): a control character is six bytes as JSON. A paste larger
  than a frame streams in chunks ([`paste`](#paste-12), `more`), each well under it.
- The header is 12 bytes, so a payload starts 4-byte aligned in a buffer that starts
  aligned. Binary prefixes below are laid out so their fields are naturally aligned.
- A reader accumulates bytes until it holds `4 + len` of them, then handles one frame.
  Frames never interleave. TCP-style partial reads are normal; handle them.

### Frame types

| type | name | direction | stream | payload |
|---|---|---|---|---|
| `0x01` | `HELLO` | client → daemon | 0 | JSON |
| `0x02` | `REQUEST` | client → daemon | 0 | JSON |
| `0x03` | `INPUT` | client → daemon | handle | raw bytes for the PTY |
| `0x04` | `FRAME_ACK` | client → daemon | handle | (1.14; renamed from `CREDIT` in 1.16) `u16 count`: acknowledge that many live `CELLS` frames on this cells subscription, freeing in-flight window slots |
| `0x81` | `WELCOME` | daemon → client | 0 | JSON |
| `0x82` | `REPLY` | daemon → client | 0 | JSON |
| `0x83` | `OUTPUT` | daemon → client | handle | `u64 seq` + raw PTY bytes |
| `0x84` | `EVENT` | daemon → client | handle | JSON |
| `0x85` | `REPAINT` | daemon → client | handle | `u64 seq, u16 cols, u16 rows, u32 flags` + VT bytes |
| `0x86` | `CELLS` | daemon → client | handle | (1.11, feature `cells`) binary packed cells & row deltas |
| `0xFF` | `ERROR` | daemon → client | 0 | JSON; the daemon closes the connection after it |

A client that receives a frame type it does not know skips it (it has `len`) and
carries on. A daemon that receives an unknown type from a client sends `ERROR` with code
`bad_frame` and closes, because a client that sends what it doesn't understand cannot be
trusted to understand the reply.

### JSON payloads

A control payload is exactly one JSON object in UTF-8, with no trailing bytes. Field
names are `snake_case`. Integers fit in 53 bits. Both sides **ignore fields they do not
know**: that is how 1.x minors add things. A missing optional field takes the default
this page gives.

### Terminal ids and handles

A terminal has two names:

- **`id`**: a string chosen by whoever creates it (`term-3`, `gx-alice`). 1 to 64 bytes
  of `[A-Za-z0-9._-]`. Requests name terminals by `id`.
- **`handle`**: a `u32` the daemon assigns at creation, never 0 and never reused within
  one namespace's lifetime (its holder's: (1.1) a terminal keeps its handle across restarts of
  the engine, crashes and upgrades alike, so a client that re-subscribes gets the same one; it
  still reads the handle from the `subscribe` reply rather than assuming it). Data frames and events carry it in `stream`, so a client routes
  them without parsing.

### `seq`: the output cursor

Each terminal counts the bytes its PTY has produced since it was created. `seq` is a
position in that count (a `u64`).

- An `OUTPUT` frame's `seq` is the position of its first byte. A subscriber's next
  `OUTPUT` starts where the previous one ended, so a jump means bytes were not delivered
  to you (see [Flow control](#flow-control)).
- A `REPAINT` frame's `seq` is the position of the first byte it does **not** include:
  the repaint shows the screen after every byte before `seq`, and output continues at
  `seq`.
- An `EVENT` that changes how bytes are read (`size`) carries the `seq` it takes effect
  at.
- (1.1) `seq` never repeats within a terminal's life, across daemon restarts too. After a crash
  it can jump forward past output the crashed engine read and never saved
  ([Restarts](#restarts-11)).

## Handshake

The first frame a client sends is `HELLO`:

```json
{"proto": [1, 0], "client": "example/0.1"}
```

- `proto`: `[major, minor]` the client speaks. Required.
- `client`: a free-form name for logs and metadata. Required. (1.9) The daemon sanitizes `client`
  once on `HELLO`: C0/C1 controls, DEL, and Unicode bidi/format characters (and line/paragraph
  separators) are stripped, and the result is clipped to at most 128 UTF-8 bytes on a character
  boundary.

The daemon replies `WELCOME`:

```json
{"proto": [1, 16], "daemon": "g3d-termd/0.2.0", "engine": "libghostty-vt/1.0.1",
 "ns": "default", "pid": 41200, "instance": "8c1f0e7a9b2d4c55", "generation": 2,
 "holder": {"pid": 41190, "version": "g3d-termd/0.2.0"}, "conn": 12,
 "features": ["raw", "view", "capture", "status", "upgrade", "env", "key", "paste", "option_as_alt", "mouse", "paste_stream", "capture_grid", "terminals_follow", "take_if_vacant", "release", "transient_take", "lease_recall", "viewport", "sync", "owner_meta", "writer_meta", "mouse_grab", "state_table", "suspend", "cells", "clipboard", "label", "pace"], "max_frame": 16777216}
```

- `proto`: the daemon's `[major, minor]`.
- `ns`: the namespace. Absent when the daemon serves an explicit `--socket`.
- `pid`: the process serving this connection (the brain, in 1.1).
- `instance` (1.1): the namespace's identity, a random hex string fixed for the holder's life.
  The same `instance` after a reconnect means the same terminals may still be there.
- `generation` (1.1): which brain this is in the holder's life: 1 for the first, +1 for each
  restart or upgrade.
- `holder` (1.1): the holder's `pid` and `version`.
- `conn` (1.9): this connection's numeric id within the current brain (`>= 1`; restarts at 1 on
  brain restart or upgrade). Matches `OwnerInfo.conn` and `WriterInfo.conn` for this connection;
  pair with `generation` across upgrades. Optional, gated on presence.
- `features`: what this daemon supports beyond the 1.0 core. A client checks a feature
  before using it. Known features: `raw`, `view`, `capture` (all in 1.0), `status`,
  `upgrade`, `env` (1.1), `key`, `paste` (1.2), `option_as_alt` (1.3), `mouse` (1.4),
  `paste_stream` (1.5), `capture_grid` (1.7), `terminals_follow` (1.8), `take_if_vacant`,
  `release`, `transient_take`, `lease_recall`, `viewport`, `sync`, `owner_meta`, `writer_meta`,
  `mouse_grab` (1.9), `state_table`, `suspend` (1.10), `cells` (1.11), `clipboard` (1.12),
  `label` (1.13), `pace` (1.15).
- `max_frame`: the largest payload either side may send.

If the majors differ, the daemon sends `ERROR` with code `version` instead and closes.
(1.1) A namespace whose engine is down answers `ERROR` `brain_failed` as soon as it accepts,
**before** reading `HELLO` ([Restarts](#restarts-11)). It keeps the connection open for a moment
(2 s), reading and discarding, so a `HELLO` written meanwhile lands; but a client must read what
is waiting even when its `HELLO` write fails (`EPIPE`, `ECONNRESET`): the `ERROR` is there, and
says why. A client in a language that dies of `SIGPIPE` by default (C) ignores it, or writes with
`MSG_NOSIGNAL`. Minors never cause a refusal at `HELLO`: a newer minor only adds fields, events and features, and
an older peer ignores them (exception: **(1.14)** `subscribe` with `mode: "cells"` requires a client
announcing `[1, 14]` or newer and is refused `unsupported` otherwise, because frame-ack pacing changes
the cells stream contract; `mode: "raw"` and `mode: "none"` continue unchanged for older clients).
Until `WELCOME`, the only frame a client may send is `HELLO`.

## Requests and replies

Every `REQUEST` payload has `req` (a client-chosen integer, unique among the requests
that connection has in flight) and `op`. The daemon answers each with one `REPLY`
carrying the same `req`. A `REQUEST` without an integer `req` can't be answered, so it is
a malformed frame: `ERROR` `bad_frame`, and the connection closes (see
[Errors and closing](#errors-and-closing)).

```json
{"req": 5, "ok": true, ...}
{"req": 5, "ok": false, "error": {"code": "no_terminal", "message": "no terminal 't9'"}}
```

Replies to one connection come back in the order its requests were sent, with two exceptions:
(1.5) a `paste` chunk is answered when its bytes are in the program's input buffer, which waits for
the program to read, and (1.9) a `sync` queued behind an open streaming `paste` waits until that
paste ends (or its writer's stalled chunk fits). In both cases, later requests on the same
connection are not blocked and their replies may come first (match them by `req`). A reply can be
preceded or followed by frames it causes (a `subscribe` reply comes before its `REPAINT`), and the
per-op text says which.

Error codes, the same for every op:

| code | meaning |
|---|---|
| `bad_request` | a field is missing (other than `req`), has the wrong type, or is out of range |
| `unknown_op` | the daemon does not know this `op` (an older daemon) |
| `unsupported` | the op is known but a mode or feature it names is not available |
| `no_terminal` | no live terminal has this `id` or `handle`. (1.10) On `subscribe` with `last_created_at`, `error.ended` (`{"at_ms", "exit"?}`) is attached iff the holder's bounded in-memory close ring (256 entries by default, `--ended-ring`, clamped to at most 32768 so a full hold `welcome` fits inside `max_frame`, oldest evicted, surviving brain restarts/upgrades and `upgrade --holder`, nothing written to disk) holds an entry matching `(id, last_created_at)`. The holder's reap is authoritative (if a brain's kill-grace backstop or owner panic recorded `exit: null` first, a later holder reap overwrites it). Against an older hold-2.3 holder (brain-only upgrade without `--holder`), the brain keeps the ring in memory for its own lifetime only — entries do not survive a subsequent brain restart until the holder is upgraded too |
| `exists` | `create` with `if_exists: "error"` named a live terminal |
| `not_subscribed` | the op needs a subscription this connection does not hold |
| `already_subscribed` | this connection already subscribes to that terminal |
| `read_only` | a `watch` subscription tried to write |
| `not_owner` | the op needs the `own` role |
| `alt_screen` | `view` on a terminal showing its alternate screen, which has no scrollback |
| `spawn_failed` | the program could not be started; `message` says why |
| `too_many` | (1.6) `create`: the namespace holds as many terminals as the daemon could take back at its next start (after a crash, at an upgrade) within its open-file limit. `message` has the arithmetic: how many it holds and can hold, what each costs then, and the limit. A terminal that ends makes room for one; a higher limit (the daemon's hard `RLIMIT_NOFILE`) takes a new namespace |
| `engine_failed` | (1.7) the terminal's engine refused a read the op needed (a `"grid"` `capture`: a cell it could not resolve). Nothing changed: the terminal and its program carry on, and `message` says what was being read. Trying again later may succeed |
| `too_large` | a frame or a field exceeded a limit; or a size the emulator could not make room for (`resize`, a `take` or a `subscribe` as `own` that sets one, and (1.9) a `release` that restores one) |
| `busy` | (1.1) the op can't run now: another one of its kind is running (`upgrade`; (1.5) another writer's streaming `paste` into the same terminal), or an upgrade is handing the terminals over (`create`, `resize`, `kill`, (1.2) `key` and `paste`, (1.4) `mouse`, and (1.9) transient `take`, transient `subscribe` and `release`, during the handoff), or (1.6) the namespace is leaving (`create`: `ERROR` `exiting` follows on the connection, [A namespace that leaves](#a-namespace-that-leaves-16)), or (1.9) too many pending `sync` requests are already queued for this connection on one terminal |
| `unsafe_paste` | (1.2) a `paste` whose text could run commands, sent without `allow_unsafe` ([`paste`](#paste-12)) |
| `paste_timeout` | (1.5) a chunk of a streamed `paste` that termd ended because its writer sent no next chunk within the paste timeout ([`paste`](#paste-12)) |
| `input_full` | (1.2) a `key` or (1.4) `mouse` whose bytes found no room in the program's input buffer (16 MiB by default): the program hasn't read its earlier input. Refused whole, nothing written. An `INPUT`, which has no reply, hears the same code in an `error` event ([Events](#events)) |
| `owned` | (1.9, feature `take_if_vacant`) `subscribe` (as `own`) or `take` with `if_vacant: true` while another connection owns the terminal; `error.owner` names the current owner (`{"conn", "client", "transient"}`) and the PTY size is untouched |
| `no_lease` | (1.9, feature `lease_recall`) `take` with `recall: true` when no matching same-generation `last_lease` exists; size, ownership, and events are untouched |

### `create`

Starts a program on a new PTY.

```json
{"req": 1, "op": "create", "id": "t1", "argv": ["bash", "-l"], "cols": 80, "rows": 24,
 "cwd": "/some/dir", "env": {"FOO": "bar"}, "if_exists": "adopt",
 "scrollback_bytes": 2097152,
 "colors": {"fg": "#cccccc", "bg": "#101214", "cursor": "#cccccc"}, "cell_px": [8, 16]}
```

| field | default | meaning |
|---|---|---|
| `id` | required | the terminal's name |
| `argv` | the user's shell, started as below | program and arguments, run directly (no shell). `argv[0]` without a `/` is looked up in the program's own `PATH` (the system's default search path when it has none), not the daemon's; not found is `spawn_failed` |
| `cols`, `rows` | required | initial size, 1 to 4096 each |
| `cwd` | the user's home directory (`/` if it doesn't exist, as `login(1)` does) | an absolute path to an existing directory the user can search; anything else is `bad_request`, naming why. It is used as given (`PWD` keeps a symlink's name), except that a path with a `.` or `..` component, which POSIX forbids in `PWD`, becomes the directory's real path (in `PWD` and the reply's `cwd`) |
| `env` | `{}` | added to the environment (below); a `null` value removes a variable |
| `env_base` | absent | (1.1) the caller's own environment, `{"NAME": "value", …}`, which the program's starts from (below). A client run from a shell sends its whole environment here, as a multiplexer's new session starts from the shell that asked; one with no shell of its own (a GUI viewer, a service, an agent) sends none and the program gets the desktop session's. `{}` is a caller with an empty environment: the program starts from the fill alone |
| `if_exists` | `"error"` | `"adopt"` returns the live terminal with this id instead of failing |
| `scrollback_bytes` | daemon default (10,000,000) | primary-screen history cap, in bytes of the emulator's memory (not of output: 10,000,000 holds roughly 14,000 rows of 80 columns, whatever their text); the daemon clamps it to its own maximum |
| `colors` | daemon defaults | the default foreground, background and cursor colours termd reports when the program asks (OSC 10/11/12). Set them to what your renderer draws |
| `cell_px` | `[8, 16]` | cell size in pixels, reported to programs that ask for the window size in pixels (`CSI 14 t`, `CSI 16 t`) |
| `label` | none | (1.13, feature `label`) the terminal's label from the start, cleaned as [`set_label`](#set_label-113) cleans it. Not applied when `if_exists: "adopt"` returns a live terminal: that one keeps its own |

**The program's environment (1.1)** is built for each `create`, later layers winning. In one
line: **a new terminal carries its creator's environment; a creator with none gets the desktop
session's.**

1. **The base.** With `env_base`, the caller's environment, as sent. Without it, the desktop
   session's: an allowlist of names, each looked up at this `create` in the platform's session
   source (Linux: the systemd user manager's environment; macOS: `launchctl getenv`), and a name
   the source lacks takes the value the daemon started with, for that name only. The allowlist
   is the locale (`LANG`, `LC_*`) and the session's handles (`DISPLAY`, `WAYLAND_DISPLAY`,
   `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `XDG_SESSION_*`,
   `XDG_CURRENT_DESKTOP`, `SSH_AUTH_SOCK`, `TMPDIR`) (`SESSION` in
   `crates/g3d-termd/src/env.rs`); the daemon's config file adjusts it (`pass`, `drop`). The
   locale is one group: when the source has any locale name, none comes from the daemon's start
   values. Nothing else of the daemon's own environment is ever a base;
2. minus what points back at the creator's tab or process: another terminal, multiplexer,
   editor or agent (`TMUX`, `STY`, `TERM_SESSION_ID`, `REX_*`, `KITTY_*`, `VSCODE_*`, `NVIM`,
   `CLAUDECODE`, …), the launcher or service unit (`INVOCATION_ID`, `NOTIFY_SOCKET`, `LISTEN_*`,
   `MEMORY_PRESSURE_*`, …) and the parent shell (`SHLVL`, `OLDPWD`, `COLUMNS`, `LINES`, …). Best
   effort: an unlisted variable rides along, as in tmux and screen. The full list is `SCRUB` in
   `env.rs` and DESIGN.md's policy table; it is the daemon's to extend, so a client relies on its
   shape (identity of other processes goes), not its exact contents;
3. the fill, what `login(1)` sets, where the base has none (an empty value is none): `HOME`,
   `USER`, `LOGNAME` from the user database (passwd); `PATH` as `login(1)` sets it; `LANG` when no
   locale is set (below); and `SHELL`, the account's shell (below), always;
4. the daemon's config file, `termd.toml` (`[env] set`), for every terminal;
5. the request's `env`;
6. termd's own, which describe this terminal: `TERM=xterm-256color`, `COLORTERM=truecolor`,
   `TERM_PROGRAM=g3d-termd`, `TERM_PROGRAM_VERSION=<version>`, `G3D_TERMD_ID=<id>`,
   `G3D_TERMD_SOCKET=<socket path>`, `PWD=<cwd>`.

[`env`](#env-11) answers which layer set each variable.

`env` and `env_base` names must match `[A-Za-z_][A-Za-z0-9_]*`, values may not contain NUL, each
`NAME=value` with its terminating NUL is at most 128 KiB (Linux's `MAX_ARG_STRLEN`, which counts
the whole string), and `argv` plus the environment total at most the host's `ARG_MAX`
(`sysconf(_SC_ARG_MAX)`: 2 MiB on Linux at the usual 8 MiB stack limit, never over the kernel's
6 MiB; 1 MiB on macOS), counted as `execve` counts them (each string with its NUL, plus a pointer
for each) (`bad_request` or `too_large`, naming the variable). A client sending its own environment leaves out what can't pass (bash's exported
functions, `BASH_FUNC_f%%`; a name or value that isn't UTF-8). The names in layer 6 are reserved
in `env`: setting or removing one is `bad_request` (in `env_base` they may appear, and layer 6
replaces them). Any other name may be set, including one layer 2 removes: the request knows what
its terminal is for.

A config file that doesn't parse fails every `create` with `spawn_failed`, its message naming the
file and the line, until it is fixed (the status document's `daemon.env.config` says so too).

With no `argv`, the program is a shell: the request's `env` `SHELL` when it gives one (an absolute
path to an executable, else `bad_request`: `SHELL` names the shell that runs, as `login(1)` and
tmux mean it), else the account's shell from the user database (passwd), else the base's `SHELL`
when it names an executable, else `/bin/sh`. `SHELL` is set to the account's choice for every
program, an explicit `argv` included (as `login(1)` sets it whatever runs); a request's own
`SHELL` wins there, as any layer-5 value does. It starts as a login shell (its `argv[0]` is `-` and the shell's name,
as `login(1)` and tmux start shells), on every platform, so the system's and the user's profile
run. Daemon settings can change the shell and turn login off. An explicit `argv` runs exactly as
given, never as a login shell.

When the environment sets none of `LC_ALL`, `LC_CTYPE` and `LANG` (an empty value is unset), the
daemon sets `LANG` to a UTF-8 locale the system has (`C.UTF-8`; on macOS the user's own locale
when installed). A locale that is set is left alone, and so is a request whose `env` (or the
config file's `set`) names any of the three, even to remove it. One that is set but doesn't load or isn't UTF-8 still starts; the
status document's `daemon.env.warnings` names it (the last such terminal) and the log says it.

Reply:

```json
{"req": 1, "ok": true, "id": "t1", "handle": 7, "pid": 41234, "created": true,
 "cols": 80, "rows": 24, "argv": ["/bin/bash"], "login": true, "cwd": "/srv/src"}
```

`created` is `false` when `if_exists: "adopt"` returned a live terminal; then `cols` and
`rows` are its current size, not the requested one. (1.1) `argv` is what actually runs (its
first element the resolved path), `login` whether it was started as a login shell, and `cwd`
where. `create` does not subscribe.

### `env` (1.1)

Feature `env`. A terminal's environment as its program started with it, each variable with the
layer that set it ([`create`](#create)).

```json
{"req": 3, "op": "env", "id": "t1"}
```

```json
{"req": 3, "ok": true, "id": "t1", "env": [
  {"name": "DISPLAY", "value": ":0", "source": "session", "via": "systemd-user"},
  {"name": "EDITOR", "value": "vim", "source": "caller"},
  {"name": "HOME", "value": "/home/user", "source": "fill", "via": "passwd"},
  {"name": "TERM", "value": "xterm-256color", "source": "termd"}]}
```

Sorted by name. `source` is `caller` (`env_base`), `session` (the desktop session's, for a
creator with none), `fill`, `file` (`termd.toml`), `request` (`env`) or `termd`. `via`, when
present, says where within it: a `session` variable's `systemd-user`, `launchd` or `daemon` (the
daemon's start value, which the session source lacked); a `fill`'s `passwd`, `login` (`PATH`),
`locale`, or for `SHELL` `setting`, `base` or `default` (below). It is what the program started
with: what it changed since in its own process isn't here. A terminal restored from a brain that
kept no record answers an empty `env`. An unknown id is `no_terminal`.

### `list`

```json
{"req": 2, "op": "list"}
```

```json
{"req": 2, "ok": true, "terminals": [
  {"id": "t1", "handle": 7, "pid": 41234, "argv": ["/usr/bin/bash", "-l"], "cwd": "/some/dir",
   "cols": 80, "rows": 24, "title": "$HOME/src", "label": "builder", "alt": false, "seq": 18211,
   "created_at": 1794480000123, "subscribers": {"own": 1, "attach": 0, "watch": 2}}]}
```

`argv` is what runs, as `create` answered it (the resolved path first). `created_at` is Unix epoch
milliseconds. `title` is the last OSC 0/2 title. (1.13, feature `label`) `label` is the terminal's
label ([`set_label`](#set_label-113)), absent when it has none. (1.9, feature `owner_meta`) `owner` (`{"conn",
"client", "transient"}`) names the current owner and is absent when ownership is vacant. Only live
terminals are listed: a terminal leaves the list when its program exits. (1.8) To learn when the
list changes without asking again, follow it ([`terminals_follow`](#terminals_follow-terminals_unfollow-18)).

### `set_label` (1.13)

Feature `label`. Gives a terminal a label: the name people and agents know it by, shown beside or
instead of its `id`. The `id` never changes (sockets, scripts and subscriptions name it); the
`title` is the program's (OSC 0/2) and changes as it likes; the label is the one a client sets,
and every client sees the same one.

```json
{"req": 30, "op": "set_label", "id": "t1", "label": "builder"}
```

```json
{"req": 30, "ok": true, "id": "t1", "label": "builder"}
```

| field | default | meaning |
|---|---|---|
| `id` | required | the terminal |
| `label` | required | the new label; `""` clears it |

termd cleans the label before it keeps it: C0/C1 controls, DEL, and Unicode bidi/format
characters (and line/paragraph separators) are stripped, as `HELLO.client` is; surrounding
whitespace is trimmed; and the result is clipped to at most 128 UTF-8 bytes on a character
boundary. The reply's `label` is the label as kept (`""` when cleared, or when nothing was left
after cleaning), so a client shows that, not what it sent. A label is not unique: two terminals may
share one.

A change reaches every client: `list` and the status document carry it, and each follower of the
set hears a `labeled` change ([`terminals_follow`](#terminals_follow-terminals_unfollow-18)), queued
before the reply. Setting the label a terminal already has changes nothing and tells no one. The
label survives restarts of the daemon's engine, a crash or an upgrade ([Restarts](#restarts-11)),
and ends with the terminal. An unknown id is `no_terminal`; `busy` while an upgrade hands the
terminals over.

A program inside a terminal can label its own: termd gives it `G3D_TERMD_ID` and
`G3D_TERMD_SOCKET` ([`create`](#create)), the terminal's id and the socket to send `set_label` on
(`g3d rename <label>` does this).

### `kill`

```json
{"req": 3, "op": "kill", "id": "t1"}
```

Closes the terminal by the close rule and replies once its program is gone: one `SIGHUP` per
process across the terminal's tree (its program and everything it started; `daemon.trees` in the
[status](#status_follow-status_unfollow-11) says how termd knows it) — the PTY's foreground group
via one process-group signal, plus per-PID signals only for strays in the tree outside that group —
then (1.5) `SIGTERM` to whatever is left of the tree, and `SIGKILL` to what is still left after a
grace (2 s by default). The PTY master stays open until the program exits, so shutdown output is
still drained and captured without an extra kernel `SIGHUP` from master close; until `exited`, the
terminal still accepts `INPUT`, `paste` and `resize`, a program that ignores `HUP` and `TERM` and
exits only on PTY EOF waits for the `TERM` and `KILL` escalation, and a dying program blocked on
writing behind a paused `Flow::Block` subscriber waits for `TERM` or `KILL` at `--kill-grace`. Its
subscribers first get `exit` and `closed` events. `"signal": "TERM"` or `"KILL"` starts the close
rule at that signal instead of `HUP` (`TERM` escalates directly to `KILL` without sending `TERM`
again and delivers no `HUP`; `KILL` ends the whole tree at once). The status document's `closes`
says what each step reached.

### `subscribe`

```json
{"req": 4, "op": "subscribe", "id": "t1", "mode": "raw", "role": "attach",
 "history_rows": 0, "flow": "lossy"}
```

| field | default | meaning |
|---|---|---|
| `mode` | required | `"raw"`: a repaint, then PTY bytes. `"none"`: no output at all (input-only, or events only). `"cells"` (1.11, feature `cells`; **(1.14)** requires client `HELLO.proto >= [1, 14]`, otherwise refused `unsupported`): binary `CELLS` snapshots and row deltas paced by [`FRAME_ACK`](#frame_ack-client--daemon-114-116) (never sends `REPAINT` or `OUTPUT`) |
| `role` | required | `"watch"`, `"attach"` or `"own"` (below) |
| `history_rows` | `0` | scrollback rows to include before the screen in the first repaint (ignored in `mode: "cells"`; view scrollback on demand with [`view`](#view)) |
| `flow` | `"block"` for `own` in `"raw"`/`"none"`, `"lossy"` otherwise | see [Flow control](#flow-control). Only `own` may ask for `"block"`. **(1.14)** `mode: "cells"` is always latest-wins (`"lossy"`) for every role; an explicit `flow: "block"` with `mode: "cells"` is refused `bad_request` |
| `cols`, `rows` | none | with `role: "own"`: resize to this as part of taking ownership |
| `if_vacant` | `false` | (1.9, feature `take_if_vacant`) with `role: "own"`: checked before resizing; refused with `owned` and `error.owner` when another connection owns the terminal (passes for a valid same-generation `lease` recall when only automatic EOF reinstatement happened since) |
| `transient` | `false` | (1.9, feature `transient_take`) with `role: "own"`: take a timerless transient lease instead of durable ownership (see [`take`](#take)) |
| `lease` | none | (1.9, feature `transient_take`) with `role: "own"` and `transient: true`: a recall token returned by an earlier transient lease in the same `WELCOME.generation` |
| `viewport` | none | (1.9, feature `viewport`) initial advisory viewer size `{"cols": C, "rows": R}` (1 to 4096 each), shown in `status`; never resizes the PTY |
| `state_events` | `false` | (1.10, feature `state_table`) opt into atomic `EVENT state` snapshots on this handle; replaces `owner`, `role`, `size`, `writer`, `modes`, `title`, and `pwd` events |
| `suspended` | `false` | (1.10, feature `suspend`) start this subscription suspended (see [`suspend`](#suspend-110)). With `state_events: true`, one initial `EVENT state` (`you.suspended: true`) still follows `REPLY` with no `REPAINT`; otherwise nothing follows `REPLY` until unsuspended |
| `last_created_at` | none | (1.10) terminal identity (`created_at`) last observed by this client for `id`. If `id` is live, `subscribe` succeeds normally and returns the live terminal's `created_at` in `REPLY` (so even a client not opting into `state_events` can tell that `id` now names a newer terminal). If `subscribe` fails with `no_terminal`, `error.ended` (`{"at_ms", "exit"?}`) is populated only when the bounded close ring has an entry matching `(id, last_created_at)` (reused ids never report an earlier terminal's end; omitting `last_created_at`, e.g. for a viewer that never observed `created_at`, yields a plain `no_terminal` without `ended`). A terminal restored from a pre-1.10 record lacking `created_at` is assigned one at restore (persisted in the holder record) |
| `pace_hz` | `60` | (1.15, feature `pace`) leading-edge frame-rate cap in Hz for `mode: "cells"` (`1` to `1000`, default `60`; `0` or `> 1000` is refused `bad_request`, directing callers to [`suspend`](#suspend-110) for `0 Hz`). Ignored for `mode: "raw"` and `mode: "none"` (still validated if given). See [`set_pace`](#set_pace-115) and [`FRAME_ACK`](#frame_ack-client--daemon-114-116) |

Roles:

- **`watch`**: read-only. `INPUT` on this subscription is refused with `read_only`.
- **`attach`**: may send `INPUT`. May not resize.
- **`own`**: may send `INPUT` and is the only subscriber that can resize. A terminal has
  at most one owner. Subscribing as `own` while another connection owns the terminal
  **takes** it, as [`take`](#take) does: the previous owner is demoted to `attach` (and
  to `flow: "lossy"`) and gets a `role` event, then, if `cols`/`rows` changed the size,
  a `size` event.

Ownership can also be **vacant**: when the owner unsubscribes or its connection closes,
the terminal has no owner. Nothing else changes: the size stays what the owner last set,
no subscriber is sent anything, and nobody can `resize` until someone becomes the owner
with `take` or by subscribing as `own`. `list` shows `subscribers.own` = 0. (A client may read a vacant, live
terminal as one whose owner went away, and take it back.)

Reply, then frames, in this order:

1. `REPLY` `{"req": 4, "ok": true, "handle": 7, "role": "attach", "seq": 18211, "cols": 80, "rows": 24}`
   (the size after any `cols`/`rows` you gave). (1.9) The reply also carries `owner_seq` (this
   terminal's per-brain monotonic ownership sequence, starting at 1, incremented before the reply
   when `role` is `"own"` and unchanged for `"attach"`/`"watch"`), and when `role` is `"own"`,
   `transient`, `generation`, and (when `transient` is `true`) `lease`. (1.10) The reply also
   carries optional `created_at` (matching `TermInfo.created_at` and `StateEvent.created_at`), so
   a viewer that does not opt into `state_events` can still detect when `id` now names a newer
   terminal than its `last_created_at`.
2. (1.10) With `state_events: true`: one `EVENT state` (marked keep so it is never dropped and does
   not count against the lossy check of a large initial repaint) at the terminal's current `ver`
   (strictly ahead of `REPAINT`), then with `mode: "raw"` (unless suspended, either via
   `suspended: true` or an active connection-wide `suspend {all: true, suspended: true}`) one
   `REPAINT` at that `seq` (and none of the seven legacy per-field events). Otherwise (1.9 and
   earlier): unless suspended, with `mode: "raw"` one `REPAINT` at that `seq`, followed by the
   terminal's state as legacy events (`modes`, then `title` if the program set one, then `pwd` if
   it reported one, then (1.9) `owner` and `writer` (`null` when vacant / none)).
3. `OUTPUT` from that `seq` on, and events as they happen.

One connection holds at most one subscription per terminal. To switch modes,
`unsubscribe` and subscribe again. To become the owner, use `take`.

(1.10) `no_terminal` reply with `error.ended` when `subscribe { id, last_created_at }` matches the close ring:

```json
{"req": 27, "ok": false, "error": {"code": "no_terminal", "message": "no terminal \"t1\"", "ended": {"at_ms": 1794519127500, "exit": {"code": 0}}}}
```

### `unsubscribe`

```json
{"req": 5, "op": "unsubscribe", "handle": 7}
```

No more frames for that handle reach this connection after the reply. Closing the
connection unsubscribes everything it held. (1.9) If the unsubscribing or closing connection
held a transient lease, termd immediately restores the pre-lease size, reinstates the prior
owner if still subscribed, and saves an inert `last_lease` recall record for this generation
(see [`take`](#take)).

### `take`

```json
{"req": 6, "op": "take", "handle": 7, "cols": 120, "rows": 40, "if_vacant": true, "transient": true}
```

Makes this connection's `attach` subscription the owner (a `watch` subscription gets
`read_only`). `cols`/`rows` are optional and resize in the same step. (1.9) Optional fields:

| field | default | meaning |
|---|---|---|
| `if_vacant` | `false` | (1.9, feature `take_if_vacant`) checked **before** resizing: if another connection owns the terminal, refuse with `owned` and `error.owner` (`{"conn", "client", "transient"}`) without touching the PTY size. Passes if this connection already owns the terminal, if ownership is vacant, or if `lease` recalls a matching same-generation `last_lease` when only automatic EOF reinstatement happened since |
| `transient` | `false` | (1.9, feature `transient_take`) take a timerless transient lease instead of durable ownership. A transient take by the current durable owner is `bad_request` |
| `lease` | none | (1.9, feature `transient_take`) requires `transient: true`; a recall token from an earlier transient lease in this `WELCOME.generation` |
| `recall` | `false` | (1.9, feature `lease_recall`) requires `transient: true` and `lease` (`bad_request` otherwise; a durable owner sending `recall: true` also gets `bad_request`). Re-grant only if `lease` matches the saved same-generation `last_lease` (same rules as ordinary recall, including passing `if_vacant: true` after an automatic EOF reinstatement); otherwise — including a transient owner recalling its own active token — refuse with `no_lease`. Every refusal leaves size, ownership, lease state, and events untouched |

Reply:

```json
{"req": 6, "ok": true, "role": "own", "cols": 120, "rows": 40, "transient": true, "generation": 2, "lease": "a1b2c3d4e5f60718293a4b5c6d7e8f90", "owner_seq": 3}
```

(`lease` is present only when `transient` is `true`; `owner_seq` is the terminal's per-brain
monotonic ownership sequence after the take — incremented before the reply when ownership or
`transient` changed so it equals the matching `EVENT owner.owner_seq`, and unchanged on a no-op
self re-take; a 1.8 daemon answers `{"req": 6, "ok": true, "role": "own"}`.) Refusal when
`if_vacant` is `true` and another connection owns the terminal:

```json
{"req": 6, "ok": false, "error": {"code": "owned", "message": "terminal \"t1\" is owned by another connection", "owner": {"conn": 12, "client": "example-client/1.0", "transient": false}}}
```

For `mode: "raw"` and `mode: "none"`, the new owner's flow becomes the `flow` it asked for when it
subscribed, else `"block"`; for `mode: "cells"` (1.14), flow always stays `"lossy"`.
The previous owner, if any, is demoted to `attach` with `flow: "lossy"`, so an owner that
stopped reading no longer holds the program back once someone takes the terminal.

**Timerless transient leases (1.9).** Every ownership claim is either durable (`transient: false`)
or a transient lease (`transient: true`), with zero timers:

- **Taking a transient lease** records `pre_lease_size` (the PTY size before the take) and
  `prior_owner` (the displaced durable owner, if any) and returns a random hex `lease` token scoped
  to the current `WELCOME.generation`. Displacing an existing transient lease inherits its original
  `pre_lease_size` and `prior_owner` (chain preservation) with a fresh `lease` token. Re-taking or
  resizing while already holding a transient lease keeps its `pre_lease_size`, `prior_owner` and
  `lease` token intact.
- **Explicit `release`** atomically restores `pre_lease_size` (or an explicit `restore` size),
  reinstates `prior_owner` as `own` with its original `flow` preference (always `"lossy"` for
  `mode: "cells"`, 1.14) if its subscription is still
  open (unsubscribing clears it; else vacant), demotes the caller in place to `attach` (`lossy`),
  and clears `last_lease`.
- **`unsubscribe` or connection EOF (`SIGKILL` / drop)** restores `pre_lease_size` and reinstates
  `prior_owner` immediately (0 ms), and saves an inert, non-owning `last_lease` record
  `{lease, pre_lease_size, prior_owner, generation}`. If restoring `pre_lease_size` fails
  (`too_large`), termd drops the lease, reinstates at the current size, and records
  `restore_failed` in the status document's `errors`.
- **Recall and invalidation:** a same-`generation` `take` or `subscribe` (`role: "own"`) with
  `transient: true` and `lease` matching `last_lease` re-grants the lease with the original
  `pre_lease_size`, `prior_owner` and `lease` token, passing `if_vacant: true` even if
  `prior_owner` was automatically reinstated on EOF. `last_lease` is invalidated immediately by any
  explicit durable or non-recall `take` / `subscribe` as `own`, any explicit `resize`, any
  `release`, terminal close, or brain `generation` change. Without `recall: true`, a stale or
  non-matching `lease` does not recall (`owned` under `if_vacant: true` if owned; otherwise a fresh
  transient lease). With `recall: true` (feature `lease_recall`), a stale or non-matching `lease`
  (including a transient owner recalling its own active token) refuses with `no_lease`, and a
  durable owner sending `recall: true` refuses with `bad_request`; both touch nothing (no resize,
  no owner or lease change, no events), so an automatic reconnect recall never takes afresh after
  another viewer took or resized the terminal.
- **Brain `upgrade`:** at the upgrade cut (`generation` `G` → `G+1`), termd restores
  `pre_lease_size` before handing the terminal over and drops all lease state.

Frames: the previous owner gets a `role` event, then (1.9) every subscriber gets an `owner` event
(when ownership or `transient` changed), then a `size` event if the size changed. The taker gets its
`REPLY`, then (1.9) the `owner` event, then the `size` event (every subscriber gets one).

### `release` (1.9)

Feature `release`. Gives up ownership in place, demoting this connection's `own` subscription to
`attach` (`flow: "lossy"`). Only the owner (`not_owner` otherwise).

```json
{"req": 22, "op": "release", "handle": 7, "restore": {"cols": 120, "rows": 40}}
```

```json
{"req": 22, "ok": true, "role": "attach", "cols": 120, "rows": 40, "owner_seq": 4}
```

(`owner_seq` is incremented before the reply and equals the matching `EVENT owner.owner_seq`.)

- For a **durable** owner: ownership becomes vacant and the PTY size stays put unless `restore`
  is given (1 to 4096 each).
- For a **transient** lessee: restores `pre_lease_size` (or `restore` if given) and reinstates
  `prior_owner` as `own` with its original `flow` preference (always `"lossy"` for `mode: "cells"`,
  1.14) if still subscribed (else vacant).
- Clears any inert `last_lease`.
- If the restore resize fails (`too_large`), nothing changes: the caller keeps ownership (and its
  lease, if transient) and receives `ok: false` with `too_large`.
- Frames: the caller gets its `REPLY`, the reinstated `prior_owner` (if any) gets a `role` event
  (`"own"`), every subscriber gets an `owner` event (`OwnerInfo` or `null`), and every subscriber
  gets a `size` event if the size changed (`owner` is always strictly before `size`).

### `viewport` (1.9)

Feature `viewport`. Records this subscriber's advisory viewport dimensions `(cols, rows)` (1 to
4096 each) for the status document (`terminals[].subscribers[].viewport`). Works on any
subscription (`watch`, `attach` or `own`, `raw` or `none`). Never resizes the PTY.

```json
{"req": 23, "op": "viewport", "handle": 7, "cols": 80, "rows": 24}
```

Reply: `{"req": 23, "ok": true}`.

### `sync` (1.9)

Feature `sync`. An input-ordered barrier on a subscribed handle (`no_terminal` or `not_subscribed`
when absent). Works on any subscription, including `mode: "none"` and `watch`.

```json
{"req": 24, "op": "sync", "handle": 7}
```

```json
{"req": 24, "ok": true, "seq": 18211}
```

`sync` answers once every earlier `INPUT`, `key`, `paste` and `mouse` operation from this
connection on `handle` has been queued to the terminal's input queue in order (not waiting for the
program to read it from the PTY), or after its `EVENT` `error`:

- any `error` event produced by an earlier `INPUT` arrives before `sync`'s `REPLY`;
- an earlier stalled streaming `paste` chunk from this connection enters the input queue (and its
  `REPLY` goes out) before `sync` answers;
- when earlier input from this connection (including the paster's own `INPUT`, `key` or `mouse`
  sent while its paste is open) is held behind an open streaming `paste`, `sync` queues behind that
  held input and answers once the paste ends and the held input is queued to the terminal in order;
- a held `sync` never blocks the connection's other requests (nor EOF detection): later requests on
  the same connection continue to be served while `sync` waits, and replies may arrive out of order
  (match them by `req`). Unsubscribing fails any pending `sync` on that handle with
  `not_subscribed`; closing the connection drops it. At most 64 pending `sync` requests may wait
  per connection on one terminal (`busy` beyond that).

`seq` is the terminal's output `seq` at the moment `sync` answers.

### `suspend` (1.10)

Feature `suspend`. Pauses or resumes frame delivery for one subscribed handle or for every handle
on this connection (`all: true`). Exactly one of `handle` or `all: true` must be given (otherwise
`bad_request`).

```json
{"req": 25, "op": "suspend", "handle": 7, "suspended": true}
```

```json
{"req": 26, "op": "suspend", "all": true, "suspended": false}
```

Per-handle and connection-wide suspend are orthogonal: a handle is effectively suspended while
`handle_suspended || conn_suspended`. Subscriptions created while `conn_suspended` is `true`
inherit `conn_suspended: true` until a later `suspend {all: true, suspended: false}` clears it, and
an individually suspended handle stays suspended across a connection-wide suspend/unsuspend cycle.

While effectively suspended:

- **Zero routine traffic:** termd queues zero `OUTPUT`, zero `REPAINT`, zero `CELLS`, zero `bell`,
  and defers all routine `EVENT state` updates (including that subscriber's own `you` changes) and
  legacy per-field events. Only fatal/lifecycle frames (`EVENT exit`, `EVENT closed`, `EVENT error`,
  `ERROR restart`, `ERROR exiting`) and `REPLY` frames to this connection's own requests go out.
- **Lossy flow control:** suspending drops any queued non-keep frames on that handle, clears any
  pending lag, demotes `flow: "block"` to `"lossy"`, and unblocks a paused PTY immediately. A
  suspended owner never counts toward `BLOCK_HIGH` or pauses PTY reads.
- **Ownership preserved:** suspending preserves the subscriber's `role` and active transient
  `lease` (including `prior_owner` reinstatement while suspended).
- **Pending history rows:** `history_rows` asked for on `subscribe {suspended: true, history_rows}`
  or via `repaint {history_rows}` while effectively suspended is remembered per subscriber as the
  largest pending count, applied to the live `REPAINT` sent on unsuspend, and cleared afterward.
- **On unsuspend (effective `true → false`):** termd restores `flow` to the subscriber's requested
  flow if `role` is `"own"` (always `"lossy"` for `mode: "cells"`, 1.14), discards any stale
  pre-suspend `FRAME_ACK` counts and resets `mode: "cells"` in-flight sliding window to `3` and token bucket to
  `3.0` (1.15; the forced `FULL` consumes 1 slot and 1.0 token on send), increments `state_ver`,
  and immediately queues one `EVENT state`
  (marked keep so it is never dropped and does not count against the lossy check) at the current
  `ver` followed by a fresh `REPAINT` (live with any pending `history_rows`, or view, for
  `mode: "raw"`) or `CELLS` (`FULL`, or `FULL | VIEW` if scrolled back, for `mode: "cells"`)
  strictly before any subsequent `OUTPUT` or `CELLS` delta (for legacy handles without
  `state_events`: `REPAINT` or `CELLS` or `size`, then `role`, then state events), then answers `ok`.

### `set_pace` (1.15)

Feature `pace`. Updates the leading-edge frame-rate cap (`pace_hz`) for one subscribed handle or
for every handle on this connection (`all: true`). Exactly one of `handle` or `all: true` must be
given (otherwise `bad_request`). `hz` must be `1` to `1000` (otherwise `bad_request`; `0` is
refused with a message directing callers to [`suspend`](#suspend-110) for `0 Hz`).

```json
{"req": 31, "op": "set_pace", "handle": 7, "hz": 120}
```

```json
{"req": 32, "op": "set_pace", "all": true, "hz": 60}
```

Changing `hz` refills the subscription's token bucket up to the current instant at its previous rate
first, then applies the new refill rate (so lowering or raising `hz` never retroactively mints or
erases already-earned tokens) and immediately recomputes any pending pace wakeup. On `mode: "raw"`
and `mode: "none"` subscriptions, `set_pace` succeeds as a no-op. Does not emit a forced `CELLS`
frame and does not change the default `60 Hz` for later `subscribe` requests that omit `pace_hz`.

### `resize`

```json
{"req": 7, "op": "resize", "handle": 7, "cols": 100, "rows": 30}
```

Only the owner. The daemon resizes its emulator (reflowing the primary screen) and the
PTY (the program gets `SIGWINCH`) as one step at one point in the byte stream, then
sends every subscriber of the terminal an `EVENT` `size` carrying that point's `seq`.
When a primary-screen resize grows `cols` or `rows` while the terminal holds scrollback,
each `mode: "raw"` subscriber also receives a live `REPAINT` right after `size` at that
same `seq`, so viewers without scrollback get the history rows pulled back onto the
screen. Every byte from that `seq` on was produced at the new size: the daemon first reads what
the program had already written (bytes waiting in the PTY were written at the old size), up to
256 KiB. A program that writes as fast as it is read has no last old-size byte to wait for: for
such a one the `seq` is where the resize landed, and bytes it wrote before it noticed the new
size follow. A resize to the current size does nothing and sends no event. (1.9) Under an active
transient lease, resizing preserves `pre_lease_size` and `prior_owner`; any successful explicit
`resize` invalidates an inert `last_lease`.

Frames: the `size` event (and that `REPAINT`) reach every subscriber, the owner too, before the
owner's `REPLY`. When the reply comes, the resize is already in the owner's own stream, at its
`seq`. (A `take` is the other way round: its `REPLY` comes first, then the `size` event.)

A size the emulator can't make room for is `too_large`, and nothing changed: the terminal
and its PTY keep their size and no event is sent. The same holds wherever a size is set: a
`take` with `cols`/`rows` that fails so leaves the owner the owner, and a `subscribe` as
`own` that fails so makes no subscription. (No size in range is refused but by the daemon
running out of memory.)

The size belongs to the owner. A subscriber whose own window is a different size sees
the owner's size in `size` events and draws within it: in raw mode, a bigger window
shows the terminal in its top-left corner, and a smaller one cuts it off.

### `repaint`

```json
{"req": 8, "op": "repaint", "handle": 7, "history_rows": 0}
```

Sends this subscriber a fresh `REPAINT`, ordered in its stream like any output: the
repaint is built at the current `seq`, after every `OUTPUT` the subscriber has already
been sent. Useful when a client has lost its own screen (a reloaded page). `mode: "raw"`
only. A client never needs one to start or to catch up: `subscribe` (so a reconnect too) and a
`lagged` resync each send a `REPAINT` already, and asking for another draws the screen twice.

### `view`

Feature `view`. Scrolls **this subscriber's** view into the terminal's scrollback. The
terminal and its other subscribers are not affected.

```json
{"req": 9, "op": "view", "handle": 7, "delta": 5}
{"req": 9, "op": "view", "handle": 7, "live": true}
```

- `delta` > 0 scrolls back that many rows, < 0 scrolls forward. `"live": true` returns
  to the live screen.
- Reply: `{"req": 9, "ok": true, "offset": 5, "max": 2310}`. `offset` is rows back from
  live (0 = live), `max` the deepest offset available now.
- While `offset` > 0, the subscriber gets no `OUTPUT`. Each change of view sends one
  `REPAINT` with `flags` bit 0 set (the viewed rows, with the cursor hidden). The view
  stays on the same content while new output arrives.
- Back at `offset` 0 the subscriber gets a live `REPAINT` (flag bit 0 clear) at the
  current `seq`, and `OUTPUT` resumes from there.
- An `INPUT` on a subscription with `offset` > 0 first returns it to live, then writes
  the bytes.
- On the alternate screen there is no scrollback, so `view` fails with `alt_screen`.
  Send the wheel to the program instead: the `modes` event says whether it asked for
  mouse reports.

### `capture`

Feature `capture`. Returns the screen as text without subscribing.

```json
{"req": 10, "op": "capture", "id": "t1", "format": "plain", "history_rows": 100, "unwrap": false}
```

`format` is `"plain"` (text only, trailing spaces trimmed), `"vt"` (text with SGR
styles) or (1.7, feature `capture_grid`) `"grid"` (the cells as data, below). `unwrap: true`
joins rows the terminal soft-wrapped. Reply for `"plain"` and `"vt"`:
`{"req": 10, "ok": true, "text": "...", "rows": 124}`. `rows` counts the terminal rows read:
the screen's and up to `history_rows` of scrollback. The reply is limited by
`max_frame` as it is sent: the text as JSON, where an ESC of `"vt"`'s styles is six bytes
and a quote or backslash two, so the limit comes sooner than the text's own size. Ask for
fewer rows if you get `too_large`; the connection stays.

`"vt"` is a replay program, not text to show: written into a terminal of the same size it
rebuilds the screen (blank cells become cursor moves, `ESC[nC`), and filtered or printed
elsewhere it is wrong. A client that draws the screen itself, or shows it in a place that is
not a terminal of that size, asks for `"grid"`, which sends no control sequences at all.

#### `"grid"` (1.7)

Feature `capture_grid`. A client that doesn't find it in `WELCOME.features` doesn't send
`"grid"` (a 1.6 daemon answers `bad_request`). The reply has `rows` as above, the terminal's
`cols`, `grid` and `cursor`, and no `text`:

```json
{"req": 11, "ok": true, "rows": 3, "cols": 12,
 "grid": [
  {"runs": [{"text": "hello "}, {"text": "world", "fg": 2, "attrs": ["bold"]}]},
  {"wrapped": true, "runs": [{"text": "> ", "fg": "#80a0ff", "bg": 236}, {"text": "漢字 é", "attrs": ["underline_curly"], "underline_color": 9}, {"text": "abcd"}]},
  {"runs": [{"text": "more"}]}
 ],
 "cursor": {"row": 2, "col": 4, "visible": true}}
```

(A 12-column terminal: the wrapped row carries all its 12 cells, `漢` and `字` two each.)

- `grid` has one entry per row read, top to bottom; with `unwrap: true`, one per line (rows the
  terminal soft-wrapped are joined into one entry, as `"plain"` joins them). With `unwrap`, the
  first entry can start mid-line, as `"plain"`'s first line can: the rows read begin where
  `history_rows` reaches, which may be a wrapped line's second row.
- A row's `runs` are its cells, left to right, in maximal spans of one style. `text` is the
  cells' characters: a wide character is in it once (its second cell adds nothing), a grapheme
  cluster whole (`e` and U+0301 are two code points of one cell), and a cell with no character
  is a space, so a gap inside a line is spaces. A cell that only has a background (an erase in a
  colour) is a space in a run with that `bg`. The cell a wide character that didn't fit left at
  the end of a wrapped row is a space too, so every cell is in `text` but a wide character's
  second.
- `text` holds no control characters: no C0 (ESC among them), DEL or C1. A cell the program put
  one in is U+FFFD. Any other Unicode the program printed is there as it printed it, format
  characters included (bidi overrides, a ZWJ inside a grapheme cluster): a reader that shows
  text somewhere they act (a terminal, a web page) handles them as it would any program output.
- Trailing cells that are blank and in the default style are left out, as `"plain"` trims
  trailing spaces; a blank with a colour or attribute stays. An empty row is `"runs": []`.
- `fg`, `bg`, `underline_color`: a palette index (a number, 0–255) or `"#rrggbb"`, as the
  program set it; absent when unset (the terminal's default). termd doesn't resolve the palette:
  the reader maps indexes to its own colours (or to the terminal's, which `REPAINT` restores).
- `attrs`: the run's flags, from `bold`, `faint`, `italic`, `blink`, `inverse`, `invisible`,
  `strikethrough`, `overline`, and at most one underline kind: `underline` (single),
  `underline_double`, `underline_curly`, `underline_dotted`, `underline_dashed`. Absent when
  none. A later minor may add names: a reader ignores one it doesn't know (and may read one that
  starts with `underline` as an underline).
- `wrapped: true`: the row goes on in the next (the terminal soft-wrapped it). Absent when false,
  and never set with `unwrap: true`. A wrapped row keeps its trailing blanks, which are inside
  the line.
- `cursor`: where the cursor is. `row` indexes `grid`; `col` is the cell column in that entry,
  counted from its start (with `unwrap`, across the joined rows: a cursor on the second row of
  an 80-column line at column 3 is `col` 83). `col` counts cells, not characters of `text`: a
  wide character is two. The cursor can be past the end of its row's runs (in the trimmed blanks,
  or on an empty row): a reader that draws it pads the row with blanks to `col`. `visible` is
  DEC mode 25. This daemon always sends it (the screen, where the cursor is, is always read); a
  reader treats it as optional. On the alternate screen everything describes that screen, which
  has no scrollback: `rows` is the screen's whatever `history_rows` asks.

The `max_frame` check above applies to the grid as JSON. The daemon stops reading as soon as
the rows read so far are over it, and answers `too_large`; its message says how far it got. A
cell the engine can't read answers `engine_failed`, and the terminal carries on.

### `key` (1.2)

Feature `key`. One key event, which termd encodes for the program as a terminal's keyboard would,
in the terminal's modes at that moment: the Kitty keyboard flags the program pushed (`CSI > u`),
xterm's modifyOtherKeys (`CSI > 4 ; 2 m`), application cursor and keypad keys (DECCKM, DECKPAM),
alt-sends-escape and backarrow (modes 1036, 67). The encoder is libghostty's, Ghostty's own, so a
key reaches a program through termd exactly as it would through Ghostty. Use it when the client
has key events but no terminal of its own that tracks those modes (a browser); a real terminal
attached to termd sees the program's mode changes in the raw output and encodes its own keys, so
it sends `INPUT`.

```json
{"req": 17, "op": "key", "handle": 7, "code": "Enter", "key": "Enter", "mods": ["Shift"], "text": "", "action": "press"}
```

The fields mean what the W3C UI Events `KeyboardEvent` fields of the same names mean:

| field | default | meaning |
|---|---|---|
| `handle` | required | the terminal; this connection must hold an `attach` or `own` subscription to it (`mode: "none"` counts), as for `INPUT` |
| `code` | `""` | the physical key, a `KeyboardEvent.code` value: `"KeyA"`, `"Digit1"`, `"Enter"`, `"ArrowLeft"`, `"NumpadEnter"`, `"F5"`. Empty or unknown: termd takes the key from `key` (a named key value, or a one-character `key` on a US layout), else the key is unidentified |
| `key` | `""` | the logical key, a `KeyboardEvent.key` value: `"a"`, `"A"`, `"!"`, `"Enter"`, `"ArrowLeft"` |
| `mods` | `[]` | the modifiers held, by their W3C names: `"Shift"`, `"Control"`, `"Alt"`, `"Meta"` (`"Super"` is the same), `"CapsLock"`, `"NumLock"`. `"AltGraph"`, `"Fn"`, `"FnLock"`, `"Hyper"`, `"ScrollLock"`, `"Symbol"` and `"SymbolLock"` are accepted and ignored: they only shape `text`. Any other name is `bad_request` |
| `text` | `""` | what the key typed, in the client's layout, after Shift, AltGr, Caps Lock, a dead key, an input method or macOS Option-as-character: `"a"`, `"A"`, `"é"`, `"å"`. Empty when it typed nothing (Enter, Tab, an arrow, a function key). With Control held it is the character without Control's change (`"c"` for Ctrl+C: the `0x03` is termd's to make). At most 4,096 bytes (`too_large`) and no control characters (`bad_request`: send the key that makes one) |
| `action` | `"press"` | `"press"`, `"repeat"` (the key held) or `"release"`. Programs see a release only when they asked for Kitty's event reporting (flag 2) |
| `option_as_alt` | `"auto"` | (1.3, feature `option_as_alt`) whether Alt is Alt when it also made `text`, as a Mac's Option does: `"auto"`, `true` or `false`, Ghostty's `macos-option-as-alt` chosen per event. Any other value is `bad_request`. A 1.2 daemon ignores the field, so a client checks the feature before relying on it |

Layouts, dead keys, input methods and Option-as-character are the client's to resolve: its OS
knows them and termd doesn't. termd works out what the W3C event doesn't carry: the key's
unshifted character, which the Kitty protocol reports (`key` when no Shift or Alt is held, a
letter lowercased, else the US layout's character for `code`), and which modifiers went into
`text` (Shift when the text isn't the unshifted character; Alt when it is another character, as
macOS Option makes one, and Option types characters), which the encoder must not report a second
time. A key event needs a key: one with neither a known `code` or `key` nor `text` is
`bad_request`.

`option_as_alt` (1.3) settles an Alt that made `text`, the same on every daemon platform:

- `"auto"`: an Alt held while `text` is another character than the key's own (`"å"` on `KeyA`)
  typed that character, and the event is encoded as Ghostty's default (`false`); any other Alt is
  Alt (`"a"` on `KeyA` with Alt held, Alt on an arrow).
- `true`: Alt is Alt. Option's character gives way to the key's own (with Shift as a US key has
  it): Option+A is Alt+A.
- `false`: Alt is a character modifier, as in Ghostty by default: no `ESC` prefix, not counted by
  modifyOtherKeys, Kitty's associated text kept (flag 16). Even Alt+A types `a`. Keys that type no
  text keep Alt (Alt+ArrowLeft is `CSI 1 ; 3 D`).

Ghostty's `left` and `right` have no counterpart: a key event can't say which Alt is held.
Option+A from a Mac browser (`code` `"KeyA"`, `key` and `text` `"å"`, `mods` `["Alt"]`) and Alt+A
(`text` `"a"`):

| event, `option_as_alt` | no mode set | Kitty flags 1 | Kitty flags 31 | modifyOtherKeys 2 |
|---|---|---|---|---|
| Option+A, `"auto"` | `å` | `å` | `CSI 97 ; 3 ; 229 u` | `å` |
| Option+A, `false` | `å` | `å` | `CSI 97 ; 3 ; 229 u` | `å` |
| Option+A, `true` | `ESC a` | `CSI 97 ; 3 u` | `CSI 97 ; 3 u` | `CSI 27 ; 3 ; 97 ~` |
| Alt+A, `"auto"` | `ESC a` | `CSI 97 ; 3 u` | `CSI 97 ; 3 u` | `CSI 27 ; 3 ; 97 ~` |
| Alt+A, `false` | `a` | `CSI 97 ; 3 u` | `CSI 97 ; 3 ; 97 u` | `a` |

What some keys become (the bytes the program reads):

| key | no mode set | Kitty flags 1 | modifyOtherKeys 2 | DECCKM on |
|---|---|---|---|---|
| Enter | `\r` | `\r` | `\r` | `\r` |
| Shift+Enter | `\r` | `CSI 13 ; 2 u` | `CSI 27 ; 2 ; 13 ~` | `\r` |
| Ctrl+C (`text` `"c"`) | `0x03` | `CSI 99 ; 5 u` | `CSI 27 ; 5 ; 99 ~` | `0x03` |
| Ctrl+Shift+A (`text` `"A"`) | `0x01` | `CSI 97 ; 6 u` | `CSI 27 ; 6 ; 65 ~` | `0x01` |
| Ctrl+Backspace | `0x17` | `CSI 127 ; 5 u` | `0x08` | `0x17` |
| Alt+B (`text` `"b"`) | `ESC b` | `CSI 98 ; 3 u` | `CSI 27 ; 3 ; 98 ~` | `ESC b` |
| ArrowUp | `CSI A` | `CSI A` | `CSI A` | `ESC O A` |
| Numpad8 (`key` `"ArrowUp"`: NumLock off) | `CSI A` | `CSI 57419 u` | `CSI A` | `ESC O A` |
| Alt+ArrowLeft | `CSI 1 ; 3 D` | `CSI 1 ; 3 D` | `CSI 1 ; 3 D` | `CSI 1 ; 3 D` |

A program that asked for no keyboard mode (no Kitty flags, no modifyOtherKeys) gets xterm's bytes
with modifyOtherKeys off where Ghostty's legacy encoding would send a protocol it never asked for:
Enter with Shift, Ctrl or Super is `\r` (with Alt, `ESC \r`); Ctrl+Shift+letter is the letter's
C0 byte; Ctrl+`[`, Ctrl+I and Ctrl+M are `ESC`, `TAB` and `CR`; Ctrl+Backspace is `^W`, the word
rubout a browser keeps Ctrl+W from (as VS Code's terminal binds it); and (1.12) `Meta`/`Super`
with printable `text` (without Control, whenever Alt would not ESC-prefix it: no Alt,
`option_as_alt` false, or DEC mode 1036 off) produces no bytes on every daemon platform (so a
macOS client forwarding an unbound Command+letter or Command+Option+letter to a remote Linux
daemon never types stray text). Every other key, and every key
once the program asks for a mode, is Ghostty's encoding. A keypad digit `code` whose `key` is a
navigation key (NumLock off) is that keypad navigation key, as Ghostty's own keyboard gives it.
`"CapsLock"` and `"NumLock"` ride in the Kitty modifiers as Ghostty sends them (Shift+Enter with
NumLock on is `CSI 13 ; 130 u` under Kitty flags).

Reply: `{"req": 17, "ok": true, "written": 7}`, the bytes written for the program (0: the key
encodes to nothing in these modes, as a release does outside Kitty's event reporting). The bytes
join the program's input exactly as an `INPUT` frame's do: in order with this connection's other
input, after a scrolled-back `view` returns to live, refused whole with `input_full` when the input
buffer is full. Errors are replies (`not_subscribed`, `read_only`, `no_terminal`, `busy`), not
`error` events.

### `paste` (1.2)

Feature `paste`. Text pasted into the terminal, framed as a terminal frames a paste: inside
`ESC [ 200 ~` … `ESC [ 201 ~` when the program asked for bracketed paste (mode 2004), else with
each line break sent as `\r`, the Enter key (a `\r\n` is one `\r`, as WezTerm's
`canonicalize_pasted_newlines` makes it: clipboard text from Windows runs
one line per line, not an empty one between). Either way the control characters xterm strips from
pasted text become spaces: NUL, BS, ENQ, EOT, ESC, DEL, and the ones a tty acts on (Ctrl+C, \, U,
Z, Q, S, W, V, R, O). So a paste never carries its own escape sequences, and can't end its bracket
early. This is Ghostty's paste encoding, run by libghostty.

```json
{"req": 18, "op": "paste", "handle": 7, "text": "one\ntwo", "allow_unsafe": false}
```

| field | default | meaning |
|---|---|---|
| `handle` | required | as for `key` |
| `text` | required | the text, as the clipboard held it |
| `allow_unsafe` | `false` | paste text that could run commands: a line break (`\n` or `\r`) the program would read as Enter because it hasn't asked for bracketed paste, or the bracketed-paste end (`ESC [ 201 ~`) when it has. Without it, such text is refused with `unsafe_paste` and nothing is written |

`allow_unsafe` is the client's answer to the question Ghostty asks with its paste confirmation
dialog (`clipboard-paste-protection`): a client with a person to ask asks after `unsafe_paste` and
sends again, one whose paste is the person's own deliberate act may send it at once, and a
script decides for itself. The bracket can't be broken either way, since the `ESC` is a space.

Reply: `{"req": 18, "ok": true, "written": 14}`, the bytes framed for the program. The bytes join
the program's input as `key`'s do, and the errors are the same, plus `unsafe_paste`, but for one
difference: a paste never fails `input_full`. When the program's input buffer has no room, the
paste waits for the program to read, and its reply waits with it (a real terminal writes its
clipboard through the PTY at the program's pace: xterm keeps what the PTY doesn't take and writes
it as the PTY drains, Ghostty queues it on its IO thread). A paste bigger than the whole buffer
goes once the buffer is empty.

**A paste of any size (1.5).** Feature `paste_stream`. A paste larger than one frame goes as
chunks of one paste, each a `paste` request, every one but the last with `"more": true`:

```json
{"req": 19, "op": "paste", "handle": 7, "text": "…the first MB…", "allow_unsafe": false, "more": true}
{"req": 20, "op": "paste", "handle": 7, "text": "…the next…", "more": true}
{"req": 21, "op": "paste", "handle": 7, "text": "…the rest"}
```

| field | default | meaning |
|---|---|---|
| `more` | `false` | more chunks of this paste follow. The paste stays open (one bracket, one set of rules) until a chunk without it |

The program gets exactly what one `paste` of the whole text would give it: the framing is decided
by the program's mode at the first chunk, `ESC [ 200 ~` comes before the first byte and
`ESC [ 201 ~` after the last; `allow_unsafe` is the first chunk's; a `\r\n` split across two chunks
is still one Enter; the stripping is byte by byte, so a boundary changes nothing. The unsafe rule is
the whole paste's: a chunk that makes it unsafe (a line break; the bracket end, also when its `ESC`
ends one chunk and `[201~` starts the next) is refused with `unsafe_paste` and none of it is
written, the paste ends there (its bracket closed: what came before it was safe, so it sits typed,
never run), and its later chunks are refused the same way, writing nothing, until the one without
`more`. Send each chunk once the previous one's reply has come: that is the flow control (a chunk
sent sooner waits on the connection, whose other requests then wait behind it). Keys, `INPUT` and
pointer events reaching the terminal while a paste is open are held and follow the paste, as a key
pressed during a paste follows it into a real terminal's PTY; they count against the input buffer
and are refused `input_full` when it is full. One paste streams into a terminal at a time: another
writer's `paste` is `busy` until it ends. A paste ends early, closed, when its writer's subscription
ends (unsubscribe, the connection closes), an upgrade's handoff cuts it (its later chunks are
`busy`: input is at most once), or its writer sends no next chunk within the paste timeout
(`g3d-termd --paste-timeout-ms`, 60,000; 0 = never) once termd has answered the last one (its later
chunks are `paste_timeout`). A writer whose paste ended early sends its chunk without `more` (empty
will do) to end the refusal. The status document shows an open paste (`terminals[].paste`). A brain
that crashes mid-paste can't close it: the program stays inside the bracket, reading what is typed
as pasted text (a shell's Enter doesn't run the line), until a later paste's end; nothing reports it.

### `mouse` (1.4)

Feature `mouse`. One pointer event on the terminal's cells, which termd encodes for the program as
a terminal's mouse reporting would, in the modes the program has asked for at that moment: the
tracking (`CSI ? 9 h` X10, `1000` normal, `1002` button-event, `1003` any-event) and the format
(the default, `1005` UTF-8, `1006` SGR, `1015` urxvt, `1016` SGR-pixels). The encoder is
libghostty's, Ghostty's own (src/input/mouse_encode.zig), so a click reaches a program through
termd exactly as it would through Ghostty. Use it when the client has a pointer but no terminal of
its own that tracks those modes (a browser); a terminal attached to termd encodes its own mouse
and sends `INPUT`.

```json
{"req": 19, "op": "mouse", "handle": 7, "action": "press", "button": "left", "col": 3.5, "row": 5.25, "mods": ["Control"]}
```

| field | default | meaning |
|---|---|---|
| `handle` | required | as for `key` |
| `action` | `"press"` | `"press"`, `"release"` or `"move"` (the pointer moved, with `button` held or `"none"`) |
| `button` | required | `"left"`, `"middle"`, `"right"`; `"none"` (a move with no button held); `"wheel-up"`, `"wheel-down"`, `"wheel-left"`, `"wheel-right"` (one notch, a press: X11's buttons 4–7); or the number `8`–`11`, X11's extra buttons (8 back, 9 forward). Anything else, a wheel that isn't a press, or `"none"` on a press or release, is `bad_request` |
| `col`, `row` | required | where the pointer is, in cells from the terminal's top-left corner, from 0: `3` is the fourth column's left edge, `3.5` its middle. The cell is the whole part (reports count from 1, so column 3 is reported as 4); SGR-pixels reads the fraction too. Values off the screen are clamped to its edge, as a terminal goes on reporting a drag that left its window |
| `mods` | `[]` | the modifiers held, W3C names as for `key`. Shift, Alt and Control ride in the report (4, 8, 16 added to the button); `"Meta"` and the lock keys have no bit |

termd drops what the program's modes don't report, as Ghostty does: anything with no tracking on;
under X10 all but a press of the left, middle or right button, and its modifiers; under normal
tracking every move; under button-event a move with no button held; buttons 10 and 11 (Ghostty has
no code for them); in the default format a cell past column or row 223, which one byte can't hold.
A move is reported once per cell: one that stays in the cell last reported is dropped (in
SGR-pixels every move is reported). A client still does well to send a move only when its cell
changes.

SGR-pixels (1016) reports the position in the terminal's pixels: `col` × the cell's width and
`row` × its height, the cell size [`create`](#create)'s `cell_px` set, what `CSI 14 t` and
`CSI 16 t` report to the program, rounded and clamped to the screen's last pixel. A client sends
the pointer's position within the cell as the fraction and never needs to know that size.

A wheel notch a program hears is a report like any press (buttons 64–67, never released). One that
the program doesn't hear is Ghostty's alternate scroll: on the alternate screen, with alternate
scroll on (mode 1007, on unless the program turns it off), `"wheel-up"` and `"wheel-down"` are the
cursor keys `CSI A` and `CSI B` (`ESC O A`, `ESC O B` under DECCKM), so a pager scrolls; anywhere
else nothing (on the primary screen the client scrolls its own view: [`view`](#view)).

What a pointer event becomes (the bytes the program reads; `·` is a space, `—` nothing):

| event | X10 (`9`) | normal (`1000`) | button-event (`1002`) | any-event + SGR (`1003`, `1006`) | any-event + SGR-pixels (`1003`, `1016`), `cell_px` 8 × 16 |
|---|---|---|---|---|---|
| `"button":"left","col":3,"row":5` | `CSI M·$&` | `CSI M·$&` | `CSI M·$&` | `CSI <0;4;6M` | `CSI <0;24;80M` |
| `"action":"move","button":"left","col":4,"row":5` | — | — | `CSI M@%&` | `CSI <32;5;6M` | `CSI <32;32;80M` |
| `"action":"release","button":"left","col":4,"row":5` | — | `CSI M#%&` | `CSI M#%&` | `CSI <0;5;6m` | `CSI <0;32;80m` |
| `"action":"move","button":"none","col":5,"row":5` | — | — | — | `CSI <35;6;6M` | `CSI <35;40;80M` |
| `"button":"right","col":0,"row":0,"mods":["Control"]` | `CSI M"!!` | `CSI M2!!` | `CSI M2!!` | `CSI <18;1;1M` | `CSI <18;0;0M` |
| `"button":"wheel-down","col":3.5,"row":5.25` | — | `CSI Ma$&` | `CSI Ma$&` | `CSI <65;4;6M` | `CSI <65;28;84M` |

The default format writes the button plus 32 and then each coordinate plus 32 as one byte, and a
release as button 3 (it can't say which); UTF-8 (1005) writes the coordinates as UTF-8 characters,
so they go past 223; SGR (1006) writes decimal numbers and ends a release with `m`; urxvt (1015)
writes decimal numbers with the default format's button code.

Reply: `{"req": 19, "ok": true, "written": 9}`, the bytes written for the program (0: the program
didn't ask to hear this event, or (1.9) another connection currently holds a `mouse_grab` and this
request was a `move` or `release`). The bytes join the program's input as `key`'s do, and the errors
are the same.

**Timerless `mouse_grab` and per-connection `last_cell` (1.9, feature `mouse_grab`).** Each
subscription keeps its own mouse encoder `last_cell` for motion deduplication, so two pointers do
not clobber each other's cell tracking. When mouse tracking is active, a non-wheel `press` that
writes bytes starts (or extends) a grab `(conn, held_buttons, last_cell)` for that connection, with
zero timers:

- While connection A holds the grab, `move` and `release` requests from any other connection B are
  dropped (`ok: true, written: 0`) so two pointers never interleave inside one drag. `wheel-*`
  notches from B pass through without disturbing A's grab.
- A non-wheel `press` from B that writes bytes ends A's grab first: termd synthesizes a release for
  each of A's held buttons at A's `last_cell` in the terminal's current mouse format, writes those
  bytes ahead of B's press, and starts B's grab.
- The grab ends when A releases all held buttons, when the program turns mouse tracking off
  (cleared without synthesizing when tracking is off after the read), when a mid-read tracking
  reset (`DECRST` clearing the last active bit of `?9`/`?1000`/`?1002`/`?1003`, `XTRESTORE`
  `CSI ? Ps r` of a mouse mode, or `RIS`) leaves tracking still on after the read (termd
  synthesizes the release(s) and remembers A's released buttons per button, just as on a cut, so
  the program never keeps a phantom held button or sees a duplicate release), or when A
  unsubscribes, disconnects (EOF), or an upgrade cut runs (termd synthesizes the release(s) at A's
  `last_cell`).
- After a cut (including during the cut itself and after a failed upgrade's resume) or a mid-read
  reset while tracking stayed on, termd keeps its synthesized release and remembers A's released
  buttons per button: A's later `move` and `release` requests for a remembered button are dropped
  with `ok: true, written: 0` (not `busy`, even during a cut) until A presses that button again or
  releases it (releasing removes only that button; pressing button X clears only X), while B is
  free because the program already saw the release.
- Button releases for currently held grab buttons — real or synthesized — are accepted even past
  the terminal's input buffer limit (`--input-buffer`), so a full input queue never traps a button
  held. The overshoot is bounded at one release per held button (a few bytes).

### `ping`

`{"req": 11, "op": "ping"}` → `{"req": 11, "ok": true}`. The daemon never pings; a
client that wants liveness pings.

### `stop`

`{"req": 12, "op": "stop"}` kills every terminal (as `kill` does) and exits the daemon
after replying. Every shell in the namespace dies. It exists for tests and for ending a
namespace on purpose; to replace the daemon, use [`upgrade`](#upgrade-11). (1.6) Every
connection hears that the namespace left, the one that asked after its reply and the others as
that reply goes out, not after it ([A namespace that leaves](#a-namespace-that-leaves-16)). The
reply itself waits for the terminals to end: a program that ignores `SIGHUP` holds it for the
close rule's steps ([`kill`](#kill)).

### `status` (1.1)

Feature `status`. The daemon's state as one document: the daemon, every terminal and its
subscribers, and recent errors. It is built for rendering as is (a status window, `g3d status`),
so a client never lists terminals and then asks each one.

```json
{"req": 13, "op": "status"}
```

Reply: `{"req": 13, "ok": true, "status": {…}}`, the document below.

### `status_follow`, `status_unfollow` (1.1)

```json
{"req": 14, "op": "status_follow", "interval_ms": 1000}
{"req": 15, "op": "status_unfollow"}
```

`status_follow` replies `{"req": 14, "ok": true, "interval_ms": 1000}` (the interval in effect:
`interval_ms` is clamped to 250–60000; default 1000; the daemon's settings may move all three),
then sends an `EVENT` `status` on stream 0 at once, and again whenever the document has changed,
no sooner than the interval after the previous one. Changes are any field except the sampled
gauges (`at`, `rss`, a terminal's `memory` and `scrollback_rows`, `snapshots.bytes`, a subscriber's
`queued`, the `*_bps` rates, a terminal's `processes` and a leftover's `processes`), or
a rate crossing zero; an interval in which any terminal produced output or took input counts as a
change, so a moving rate stays current. A rate still decaying over its 5 s window after the bytes
stopped is not a change until it reaches zero (one burst of output costs a document or two, not
one per interval for 5 s). With nothing changing, a keepalive arrives every 30 s with
fresh gauges. A status event is dropped, not queued, when the connection is behind on its earlier
ones: the next one replaces it. `status_follow` again changes the interval; `status_unfollow`
stops them; closing the connection does too. A connection that only follows status (and pings,
and (1.8) follows the set of terminals) doesn't keep an empty daemon alive ([Transport](#transport)): when the namespace leaves (idle
exit, `stop`, the holder's `SIGTERM`), each follower gets a last document with `daemon.exiting:
true`, (1.6) `daemon.exit_reason` saying which of the three it was, and no terminals, then the
connection closes. That document is a follower's notice: it gets no `ERROR` `exiting` ([A
namespace that leaves](#a-namespace-that-leaves-16)).

The document (the `EVENT` carries it with `"ev": "status"` added; numbers are integers, times are
Unix epoch milliseconds, sizes are bytes):

```json
{"at": 1794519127407,
 "daemon": {
   "version": "g3d-termd/0.2.0", "engine": "libghostty-vt/1.0.1", "proto": [1, 16],
   "ns": "default", "socket": "/run/user/1000/g3d/termd-default.sock",
   "log": "/home/user/.local/state/g3d/termd-default.log", "exiting": false,
   "instance": "8c1f0e7a9b2d4c55", "started_at": 1794518713751, "connections": 4,
   "holder": {"pid": 41190, "version": "g3d-termd/0.2.0", "hold": [2, 5], "rss": 3145728, "upgrades": 1},
   "brain": {"pid": 41200, "generation": 2, "started_at": 1794519100000, "rss": 41943040,
             "restarts": {"crash": 1, "watchdog": 0, "upgrade": 0},
             "last_start": {"reason": "crash", "at": 1794519100000, "exit": {"signal": "SEGV"},
                            "restored": {"exact": 0, "snapshot": 3, "blank": 0}, "unseen": 512}},
   "snapshots": {"interval_ms": 2000, "bytes": 1835008},
   "env": {"source": "systemd-user",
           "config": {"path": "/home/user/.config/g3d/termd.toml", "state": "loaded"}, "warnings": []},
   "trees": {"mode": "cgroup", "unit": "g3d-termd-default-41180.service"},
   "leftovers": [
     {"id": "t3", "pid": 41260, "since": 1794519000000, "processes": [{"pid": 41266, "comm": "sleep"}]}],
   "closes": [
     {"id": "t4", "at": 1794519050000, "steps": [
       {"signal": "HUP", "procs": [{"pid": 41270, "comm": "bash"}, {"pid": 41275, "comm": "vim"}]},
       {"signal": "TERM", "procs": [{"pid": 41275, "comm": "vim"}]}]}]},
 "terminals": [
   {"id": "t1", "handle": 7, "pid": 41234, "argv": ["/bin/bash"], "login": true, "cwd": "/srv/src",
    "pwd": "/srv/src/app", "title": "$HOME/src/app", "label": "builder", "cols": 120, "rows": 40, "alt": false,
    "created_at": 1794480000123, "seq": 18211, "saved_seq": 17904, "out_bps": 1253000, "in_bps": 12,
    "last_output_at": 1794519127390, "flow": "live", "input_queued": 0,
    "scrollback_rows": 1567, "memory": {"resident": 1986560, "compressed": 0},
    "restored": "snapshot", "processes": 3,
    "owner": {"conn": 12, "client": "example-client/1.0", "transient": false},
    "last_writer": {"conn": 12, "client": "example-client/1.0"},
    "subscribers": [
      {"conn": 12, "client": "example-client/1.0", "pid": 5011, "role": "own", "mode": "raw",
       "flow": "block", "queued": 0, "lagging": false, "lags": 0, "view": 0,
       "viewport": {"cols": 120, "rows": 40}}]}],
 "errors": [
   {"code": "brain_crash", "message": "brain exited on SIGSEGV; 3 screens restored from snapshots, 512 bytes unseen",
    "first_at": 1794519099900, "at": 1794519099900, "count": 1}]}
```

`daemon`:

| field | meaning |
|---|---|
| `version`, `engine`, `proto`, `ns`, `instance` | as in `WELCOME` |
| `socket`, `log` | where the daemon listens and logs (absolute paths) |
| `exiting` | `true` only in the last document a follower gets before the namespace leaves (idle exit, `stop`, the holder's `SIGTERM`); the connection then closes. The socket is already gone by then: a `connect` finds nothing (`ENOENT`), and a new daemon can take the name at once. An empty namespace leaving, not a failure |
| `exit_reason` | (1.6) only with `exiting: true`, why the namespace leaves: `"stop"` (a client's `stop`), `"sigterm"` (`SIGTERM` to the holder) or `"idle"` (the idle exit). Absent from every other document, and from a daemon before this field: a client that finds `exiting` without it knows the namespace left on purpose and not which way ([A namespace that leaves](#a-namespace-that-leaves-16)) |
| `started_at` | when the holder started: the namespace's age. Uptime is `at − started_at` |
| `connections` | client connections open now, status followers included |
| `holder` | `pid`, `version`, `hold` (the internal holder/brain protocol version), `rss` (absent when it can't be measured), (1.5) `upgrades` (times the holder has replaced itself in place with [`upgrade`](#upgrade-11)'s `holder`: the same `pid`, a new `version`) |
| `brain` | `pid`, `generation`, `started_at`, `rss`; `restarts` counts brain starts by cause (`crash`: exited without a handoff; `watchdog`: killed for not answering; `upgrade`: replaced on purpose); `last_start`: why the current brain started (`"first"`, `"crash"`, `"watchdog"`, `"upgrade"`), when, how the previous one ended (`exit`: `code` or `signal`, as in the `exit` event), `failed_at` when the brain had been failed before this one started (no brain ran from then until `at`; absent otherwise), and how many terminals came back each way (`restored`, below). `unseen` is the total output the previous brain read but never saved (0 after an upgrade): missing from screens and history, and each terminal's share is its own `unseen`. A client that was subscribed may have received some of it live before the crash; its own loss is the gap between the last `seq` it saw and the `seq` of its re-subscribe's `REPAINT` |
| `snapshots` | crash-restore saving: the interval and the bytes held |
| `trees` | (1.5) how the daemon knows each terminal's processes, its **tree**: `mode` `"cgroup"` (Linux, a namespace started with `--daemon` under a systemd user manager: each terminal its own cgroup, a leaf of the daemon's service's, `unit`), or `"session"` (each terminal's session: the processes whose session id is its program's pid; `why` says why not a cgroup). A cgroup holds everything the program started however it forked; a session loses a process that called `setsid` |
| `leftovers` | (1.5) what terminals whose programs exited on their own left running (a `nohup` job), each `id`, the program's `pid`, `since` (when it exited) and `processes` (`pid`, `comm`); listed until they end, which is with the namespace at the latest; a namespace holding them is not idle |
| `closes` | (1.5) the latest closes (`kill`, a namespace's end), newest first: each step of the close rule (`HUP` to every process in the tree, `TERM` to what was left, `KILL` to what was still left) with the processes it reached (`procs`). A close that needed `KILL` is also an error, `killed` |
| `env` | `source`: where a terminal whose creator sends no environment looks the session's names up (`"systemd-user"`, `"launchd"`, or `"daemon"`: the daemon's start values, when no session source answers or the daemon is set so); `config`: the daemon's `termd.toml`, its `path`, its `state` (`"absent"`, `"loaded"`, `"error"`) and, while it is bad, its `error` (naming the line); `warnings` (strings: no UTF-8 locale to fill, the session source unreachable while it is, a bad config file, the last terminal whose set locale doesn't load or isn't UTF-8) |

Each of `terminals` (one per live terminal; the count is the array's length):

| field | meaning |
|---|---|
| `id`, `handle`, `pid`, `argv`, `cwd`, `created_at`, `seq`, `title`, `alt` | as in `list` (`argv` is what actually ran) |
| `label` | (1.13, feature `label`) as in `list`: the terminal's label, absent when it has none |
| `login` | started as a login shell, as in the `create` reply |
| `pwd` | the directory the program last reported (OSC 7), absent if none |
| `cols`, `rows` | the size now |
| `out_bps`, `in_bps` | output and input bytes per second over the last 5 s |
| `last_output_at` | when output last arrived; absent until this brain has seen output from the terminal (one with no output yet, or one restored after a restart and quiet since: the time is not carried across a restart) |
| `flow` | `"live"` (termd reads the program's output as it comes), `"blocked"` (a `block` owner is behind and termd has stopped reading; the program waits), `"paused"` (an upgrade's cut) |
| `input_queued` | input bytes waiting for the program to read them: the input buffer's, (1.5) an open paste's chunk waiting for room, and the input held behind the paste |
| `scrollback_rows`, `memory` | history rows held; the emulator's `resident` and `compressed` bytes |
| `restored` | how this terminal came back at the current brain's start: `"exact"` (an upgrade's handoff, or a crash while it had been quiet since its last snapshot), `"snapshot"` (a crash, from a saved snapshot), `"blank"` (a crash with no usable snapshot: the program's own redraw is all there is), or absent (started under this brain). A terminal restored from a snapshot saves a new one at the next interval even while quiet, so a second crash restores it exact |
| `unseen` | with `restored`: this terminal's output the previous brain read and never saved (0 when `exact`) |
| `saved_seq` | (1.5) the `seq` a crash now would bring it back to: its newest crash-restore save's (a snapshot, every `snapshots.interval_ms` while its `seq` moves; an upgrade's handoff), so a crash now loses `seq − saved_seq`. A change like any other field: a follower hears the save. Absent while a terminal restored from a snapshot or blank waits for its first save. It is what the daemon's holder has confirmed it keeps: a save the holder had no descriptor for doesn't move it (the error `unsaved` says so), and the daemon tries again at the next interval |
| `processes` | (1.5) how many processes its tree holds now (its program and everything it started); a gauge, like `memory` |
| `paste` | (1.5) the paste streaming into it now, absent when none is: `conn` (its writer's connection), `since` (its first chunk), `written` (bytes of its text the program has been given), `idle_since` (when termd answered its last chunk and began waiting for the writer's next; absent while a chunk waits for room). An `idle_since` long ago is a writer gone quiet, which the paste timeout ends |
| `owner` | (1.9, feature `owner_meta`) the current owner `{"conn", "client", "transient"}`, absent when ownership is vacant |
| `last_writer` | (1.9, feature `writer_meta`) the connection `{"conn", "client"}` that most recently wrote interactive input (`INPUT`, `key`, `paste`, or non-wheel `mouse` press; excluding focus reports `\x1b[I`/`\x1b[O`, wheel, and daemon query replies), absent until someone writes or after that subscriber leaves |
| `subscribers` | one per subscription: `conn` (the connection's number in this daemon), `client` (its sanitized `HELLO` name), `pid` (the peer's, from its credentials), `role`, `mode`, `flow`, `queued` (bytes waiting to be written to it), `lagging` (dropping until it catches up), `lags` (resyncs so far), `view` (its `view` offset, 0 = live), (1.9) `viewport` (`{"cols", "rows"}`, absent until set by `viewport` or `subscribe.viewport`), and (1.10) `suspended` (`true` while suspended, omitted when `false`) |

`errors`: the last 32 distinct errors (by `code` and terminal), newest first, each `code`,
`message`, `first_at`, `at` (the latest), `count`, and `id` when it concerns one terminal. Codes are
the request, event and connection codes above (`spawn_failed`, `too_many`, `input_full`, `panic`,
and `no_descriptors` with how many connections were refused) plus `lagged` (a lossy
subscriber fell behind and was resynced), `restore` (a terminal that could not come back),
`upgrade_failed`, `brain_crash`, `brain_watchdog` and `brain_failed` (why this brain started, and
that no brain ran for a while before it), (1.5) `killed` (a close whose processes outlived
`SIGHUP` and `SIGTERM`), (1.6) `unsaved` (a terminal's screen could not be saved for a crash:
the daemon had no descriptor to keep it in; its `saved_seq` stays where it was), and (1.9)
`restore_failed` (restoring a transient lease's pre-lease size on disconnect or upgrade cut failed).
The list is the current brain's: a restart starts it over with the reason for the restart. They are
for people; nothing depends on reading them.

Like every payload, the document only grows: a client renders the fields it knows and ignores
the rest.

### `terminals_follow`, `terminals_unfollow` (1.8)

Feature `terminals_follow`. The set of terminals, then an event each time it changes: a terminal
is created, its program exits, it closes, (1.13) its label changes. Nothing is sent on an interval: a namespace where nothing
is created or ends sends a follower nothing. A client that would otherwise ask `list` again and
again (or read the status document for the same thing) follows this instead.

```json
{"req": 20, "op": "terminals_follow"}
{"req": 21, "op": "terminals_unfollow"}
```

`terminals_follow` replies the terminals there now, each a [`list`](#list) entry:

```json
{"req": 20, "ok": true, "terminals": [
  {"id": "t1", "handle": 7, "pid": 41234, "argv": ["/usr/bin/bash", "-l"], "cwd": "/some/dir",
   "cols": 80, "rows": 24, "title": "$HOME/src", "label": "builder", "alt": false, "seq": 18211,
   "created_at": 1794480000123, "subscribers": {"own": 1, "attach": 0, "watch": 2}}]}
```

Then each change is an `EVENT` on stream 0 (one per line here):

```json
{"ev": "terminal", "change": "created", "id": "t2", "handle": 8, "pid": 41301, "argv": ["/usr/bin/bash", "-l"], "cwd": "/some/dir", "cols": 80, "rows": 24, "title": "", "alt": false, "seq": 0, "created_at": 1794480061000, "subscribers": {"own": 0, "attach": 0, "watch": 0}}
{"ev": "terminal", "change": "labeled", "id": "t2", "handle": 8, "label": "reviewer"}
{"ev": "terminal", "change": "exited", "id": "t2", "handle": 8, "code": 0, "seq": 412}
{"ev": "terminal", "change": "closed", "id": "t2", "handle": 8}
{"ev": "terminals_lagged"}
{"ev": "namespace", "exiting": true, "exit_reason": "stop"}
```

- **`created`**: the terminal's `list` entry as it stood when it began serving (a new one's `seq`
  is 0 and its `title` empty; `subscribers` is all zeros, as `create` doesn't subscribe). It comes
  before any other event about that terminal, and to a connection that follows and creates it,
  before its `create` reply. A `create` that fails announces nothing. (1.13) Its `label` is there
  when `create` gave one.
- **`labeled`** (1.13, feature `label`): its label changed ([`set_label`](#set_label-113)): `label`
  is the label now, `""` when cleared. To a connection that follows and sets it, it comes before
  its `set_label` reply. A `set_label` that changes nothing tells nothing; one on a terminal that
  closes first is not told (its `closed` is its last event).
- **`exited`**: its program exited. `code` or `signal` and `seq` as in the [`exit`](#events)
  event: only the one that applies, neither when termd couldn't learn the status (a terminal that
  failed inside termd, `panic`); `seq` is the end of its output.
- **`closed`**: the terminal is gone and its handle dead; always its last event. By the time it is
  sent, `list` no longer has the terminal. An id can be created again once its terminal is gone
  (with a new handle): its `created` comes after the old handle's `closed`, so a client may key on
  the id.
- In this daemon a terminal closes when its program exits (what the program left running is a
  leftover in the status document, not a terminal), so every close is `exited` then `closed` at
  once: a program that ended by itself, a `kill`, a `stop`, a panic. A client keys a terminal's end
  on `closed`, not on `exited`: a later minor may keep a terminal open after its program exits.
- `change` is a closed list in each minor (1.8: `created`, `exited`, `closed`; (1.13) `labeled`);
  a client ignores one it doesn't know, as it ignores unknown events.

**The set and the events meet exactly.** The set in the reply and the events after it have no
gap and no overlap: a terminal created or closed while `terminals_follow` runs is either in the set
or told after the reply, never both and never neither. Every follower hears changes in the order
they happened in termd, so two followers agree. `terminals_follow` again answers a fresh set and
the events go on from it (changes sent before its reply are already in that set); a client that
lost track of the set asks so.

**Nothing is dropped or merged** (unlike the status document): changes are rare and small. A
follower whose terminal events not yet written to it would pass a bound, 1 MiB by default
(`g3d-termd --terminals-follow-queue`; thousands of events), gets `{"ev": "terminals_lagged"}`
instead and no `terminal` event after it, until it sends `terminals_follow` again for a fresh set.
A follower with nothing waiting always gets the next event, whatever the bound. Only a follower
that stops reading meets it, or one whose connection is stuck behind a flood of
another subscription's output, which goes first ([Flow control](#flow-control)): follow the set on
a connection of its own. `terminals_unfollow` replies `{"req": 21, "ok": true}` and stops the events
(one already on its way may come before the reply); closing the connection stops them too.

**The namespace's end.** A connection that only follows (the set, the status document) and pings
doesn't keep an empty daemon alive ([Transport](#transport)). When the namespace leaves (idle exit,
`stop`, the holder's `SIGTERM`), its terminals end first, so a follower hears `exited` and `closed`
for each as it ends (and `closed` for any still in its set after that), then `{"ev": "namespace",
"exiting": true, "exit_reason": "…"}` with the reason's word ([A namespace that
leaves](#a-namespace-that-leaves-16)), then the connection closes. That event is its notice: it
gets no `ERROR` `exiting`. A connection that follows the status document too gets the `namespace`
event, then its last document. A lagged follower gets the `namespace` event but no `closed`. A
`terminals_follow` sent as the namespace leaves answers an empty set, then the `namespace` event.

**Restarts.** Connections don't survive a restart of the daemon's engine, a crash or an upgrade
([Restarts](#restarts-11)), so neither does following; the terminals do. A follower reconnects as
the restart rules say and, with the same `WELCOME.instance`, follows again: the set it answers is
the truth. A terminal it knew that is not in it closed while it was away (nothing replays that
`closed`); one it didn't know was created meanwhile. A terminal's handle survives restarts, so one
it knew that is still there has the same handle. A different `instance` is a new namespace: every
terminal it knew is gone.

### `upgrade` (1.1)

Feature `upgrade`. Replaces the daemon's engine (the brain) without ending any terminal:

```json
{"req": 16, "op": "upgrade", "binary": "/opt/g3d/bin/g3d-termd"}
```

`binary` is optional (default: the path the daemon was started from, where a new build would be
installed). The reply `{"req": 16, "ok": true, "generation": 2}` means the upgrade has started;
`generation` is the current brain's. If the new engine takes over, every connection then gets
`ERROR` `restart` and closes, and a reconnect's `WELCOME` shows a higher `generation`. If it
doesn't, connections stay open and the status document's `errors` carries `upgrade_failed`.
`bad_request` when `binary` isn't an executable file; `busy` while another upgrade runs.

While the daemon hands its terminals over (a fraction of a second), `create`, `resize` and `kill`
answer `busy`, and `INPUT` is dropped with an `error` event `busy`: input is at most once, so what
the handoff didn't carry is not kept. New connections wait in the socket's backlog. When the
upgrade doesn't happen, the connection that asked gets an `EVENT` on stream 0:
`{"ev": "upgrade_failed", "message": "…"}`, and everything carries on.

(1.5) `"holder": true` replaces the holder too (`g3d upgrade --holder`, DESIGN.md "Upgrading the
holder"): the process that keeps every terminal re-execs into `binary` in place, the same `pid`, so
no program notices. To a client it is the same upgrade: the same reply, `busy` window, `ERROR`
`restart` and `upgrade_failed`, a `WELCOME` with the same `instance` and a higher `generation`
after it, and the status document's `daemon.holder.upgrades` one higher (its `version` the new
binary's). A holder from before 1.5 answers `holder: true` with `unsupported`.

## Data frames

### `INPUT` (client → daemon)

`stream` is the handle; the payload is bytes to write to the PTY, as a keyboard would
send them, encoded by the client for the program's modes (a terminal attached to termd does that
from the raw output it shows). A client with no terminal of its own sends [`key`](#key-12),
[`paste`](#paste-12) and [`mouse`](#mouse-14) instead, and termd encodes them. (1.2) The connection must hold an `attach` or `own` subscription to that handle
(`mode: "none"` counts). Otherwise the daemon sends an `EVENT` `error` with code
`not_subscribed` or `read_only` and drops the bytes. `INPUT` has no reply.

termd writes input from all writers to the PTY in the order it receives it, without
merging or splitting a frame. Two writers typing at once interleave at frame boundaries.

### `OUTPUT` (daemon → client)

```
offset  size
0       8     seq   u64 LE
8       n     bytes exactly as the PTY produced them
```

The bytes are not filtered, translated or re-encoded, and frame boundaries mean
nothing: a frame can end in the middle of an escape sequence or a UTF-8 character. Feed
them to a VT emulator in order.

### `REPAINT` (daemon → client)

```
offset  size
0       8     seq    u64 LE  output continues at this position
8       2     cols   u16 LE  the size the repaint is drawn at
10      2     rows   u16 LE
12      4     flags  u32 LE  bit 0: a scrollback view (see `view`); other bits 0
16      n     VT bytes
```

Writing the VT bytes to an emulator (or a real terminal) of `cols` × `rows` makes it
show what termd's emulator shows, so the `OUTPUT` that follows parses correctly. A
repaint:

1. aborts any unfinished escape sequence (`CAN`, `0x18`, then `ST`, `ESC \`) and ends
   synchronized output (`CSI ? 2026 l`), then leaves the alternate screen (`CSI ? 1049 l`)
   and soft-resets (`CSI ! p`, which resets modes, styles and margins but not colours or
   scrollback), and puts back what a soft reset leaves alone: autowrap on (`CSI ? 7 h`),
   mouse reporting, focus events and bracketed paste off, Kitty keyboard flags 0
   (`CSI = 0 ; 1 u`). In VT100-compatible emulators `CAN` cancels an open `CSI`, `OSC` or
   `DCS` without dispatching it and the `ST` is a no-op; an emulator that ignores `CAN`
   inside an `OSC` or `DCS` string still leaves the string at `ST`, though it may dispatch
   the truncated string first,
2. homes the cursor and clears the screen (`CSI H`, `CSI 2 J`),
3. with `history_rows` > 0, first prints that many scrollback rows (styled text) so
   they scroll into the client's own scrollback, then clears again,
4. redraws the screen: cell text and styles; the modes that differ from their defaults
   (including the alternate screen, cursor visibility, mouse and bracketed paste);
   scrolling margins, tab stops, character sets, keyboard modes and the cursor's
   position, style and hyperlink,
5. sets the colours the program changed (OSC 4 palette entries, OSC 10/11/12) and the
   title (OSC 2),
6. ends with the program's unfinished escape sequence, if `seq` fell in the middle of
   one, so the first `OUTPUT` byte continues it.

A repaint always clears synchronized output (mode 2026) and never turns it on, even if
the program had it on: a client would otherwise wait for an end that already happened or
was lost when its stream broke.

A repaint can only rebuild the screen being shown. While a program is on the alternate
screen, the primary screen behind it is not in the repaint. When the program leaves the
alternate screen, your emulator shows an empty primary screen where termd's shows the
old one. Ask for another `repaint` then if that matters.

### `CELLS` (daemon → client) (1.11, feature `cells`)

Delivered on `mode: "cells"` handles instead of `REPAINT` and `OUTPUT`. All multi-byte
integers are little-endian. Because the frame header is 12 bytes, the payload starts
4-byte aligned.

Fixed header (32 bytes):

```
offset  size  type  field
0       8     u64   seq              PTY byte offset this snapshot reflects
8       8     u64   frame_id         per-subscription counter (1 on FULL, +1 per delta)
16      2     u16   cols             grid width in cells (1..=4096)
18      2     u16   rows             grid height in cells (1..=4096)
20      4     u32   flags            bitmask (below)
24      2     u16   cursor_col       0-based viewport column (< cols; preserved when hidden via DECTCEM, 0 on VIEW)
26      2     u16   cursor_row       0-based viewport row (< rows; preserved when hidden via DECTCEM, 0 on VIEW)
28      1     u8    cursor_flags     bit 0: visible, bit 1: blink, bit 2: wide_tail,
                                     bits 3..5: shape (0=Block, 1=Bar, 2=Underline, 3=BlockHollow),
                                     bit 6: password_input, bit 7: 0
29      1     u8    format_ver       1
30      2     u16   dirty_row_count  number of RowRecord entries (0..=rows)
```

`flags` bits (bits 8..31 reserved, must be 0):

- `0x0000_0001` (`FULL`): full screen replacement (`frame_id` must be 1). Rows omitted from
  `dirty_row_count` are blank default-styled unwrapped rows; if `HAS_COLORS` is absent,
  OSC 4/10/11/12 overrides reset to none; hyperlinks reset to empty if `HAS_HYPERLINKS` is absent.
- `0x0000_0002` (`VIEW`): scrollback slice (`Op::View`), always paired with `FULL`; cursor hidden.
- `0x0000_0004` (`SYNC_ACTIVE`): `DECSET 2026` (`Mode::SYNC_OUTPUT`) is active at `seq` and the
  daemon has not released the frame past its 1 s hold bound (1.14: frames released at the bound,
  subsequent frames in that released episode, and the terminal's final exit screen carry `0`
  because the daemon has decided to show them; see [`FRAME_ACK`](#frame_ack-client--daemon-114-116)).
- `0x0000_0008` (`HAS_COLORS`): optional `ColorOverrides` section follows.
- `0x0000_0010` (`HAS_HYPERLINKS`): optional `HyperlinkSection` follows the cluster table.
- `0x0000_0020` (`HAS_SCROLL`): optional 8-byte `ScrollShift` follows the header (delta frames only, never paired with `FULL`).
- `0x0000_0040` (`REVERSE_VIDEO`): `DECSCNM` (`Mode::REVERSE_COLORS`, `?5h`) is active at `seq`.
- `0x0000_0080` (`USES_SYNC`): (1.14) per-episode signal set on a subscriber's live `CELLS` frame
  when at least one synchronized update (`DECSET 2026`) opened on the terminal since the last live
  `CELLS` frame sent to that subscriber (or before its initial `FULL`). Subsequent frames without a
  new `DECSET 2026` open — and scrollback `VIEW` slices — carry `0`, so a viewer that backs off its
  clear hold for plain programs is not re-latched until a program opens another update. The daemon
  holds an open update itself (see below), so `SYNC_ACTIVE` no longer tells a viewer that a program
  works this way.

Sections following the 32-byte header, in order:

1. **Optional `ScrollShift`** (present iff `HAS_SCROLL`, 8 bytes):
   `u16 top, u16 bottom, i16 delta, u16 reserved(0)` with `top < bottom <= rows`, `delta != 0`,
   `|delta| < bottom - top`. Applied to existing cells, wrapped flags, and hyperlink spans before
   `dirty_rows` and `HyperlinkSection`; vacated rows inside `[top, bottom)` become blank.
2. **Optional `ColorOverrides`** (present iff `HAS_COLORS`):
   `ColorSpec fg, ColorSpec bg, ColorSpec cursor, u16 palette_count (0..=256), u16 pad(0)`,
   followed by `palette_count` 4-byte `[idx, r, g, b]` entries in strictly ascending `idx` order.
   Each `ColorSpec` is 4 bytes: `[0, 0, 0, 0]` (`Default`), `[1, idx, 0, 0]` (`Palette`), or
   `[2, r, g, b]` (`Rgb`). Override `fg`/`bg`/`cursor` use only `Default` or `Rgb`.
3. **Style table** (always present):
   `u16 style_count, u16 pad(0)`, followed by `style_count` 16-byte `WireStyle` entries:
   `ColorSpec fg, ColorSpec bg, ColorSpec ul, u16 attrs, u16 pad(0)`.
   `attrs` bits: 0 `BOLD`, 1 `DIM`, 2 `ITALIC`, 3 `BLINK`, 4 `INVERSE`, 5 `CONCEAL`, 6 `STRIKE`,
   7 `OVERLINE`, 8..10 `UNDERLINE` (0=None, 1=Single, 2=Double, 3=Curly, 4=Dotted, 5=Dashed),
   11 `UNDERLINE_COLOR`, 12..15 reserved (`0`).
4. **Dirty rows** (`dirty_row_count` entries, strictly ascending `row_y < rows`):
   `u16 row_y, u8 row_flags (bit 0: soft_wrapped; bits 1..7: 0), u8 pad(0), u16 cell_count (0..=cols), u16 pad2(0)`,
   followed by `cell_count` 8-byte `WireCell` entries:
   `u32 content, u16 style_idx, u8 width (0=wide tail, 1=narrow, 2=wide head), u8 pad(0)`.
   `content == 0` is blank; `1..0x110000` is a non-control Unicode scalar (C0 `0x01..=0x1f`,
   DEL `0x7f`, and C1 `0x80..=0x9f` are rejected); `>= 0x110000` indexes the frame's
   cluster table at `content - 0x110000`. Wide cells must appear in paired `(width=2, width=0)`
   entries within the row (`width=0` must have `content == 0` and immediately follow `width=2`).
   Columns `[cell_count..cols]` become default blank cells.
5. **Cluster table** (always present):
   `u32 cluster_count`, followed by `cluster_count` entries of `u16 byte_len (1..=1024)` + UTF-8 bytes
   containing no C0/DEL/C1 control scalars. Every entry `0..cluster_count` must be referenced by at
   least one cell in `dirty_rows` (unreferenced entries are rejected).
6. **Optional `HyperlinkSection`** (present iff `HAS_HYPERLINKS`):
   `u16 uri_count`, `uri_count` entries of `u16 byte_len (1..=4096)` + UTF-8 bytes, `u32 span_count`,
   and `span_count` 8-byte spans `u16 row, u16 start_col, u16 end_col, u16 uri_idx` strictly sorted
   and non-overlapping by `(row, start_col)`. Every span's `row` must appear in the frame's dirty
   rows; on a delta frame, every row in `dirty_rows` replaces its previous hyperlink spans with the
   spans for that row (or empty if none).

Lifecycle: `EVENT state` is always queued strictly ahead of any `CELLS` frame at the new state/size.
`FULL` frames are sent on initial subscribe (unless suspended), every resize, `repaint`, `view`
(`FULL | VIEW` when scrolled back, `FULL` on return to live or input/paste snap-to-live), unsuspend,
and `Flow::Lossy` lag recovery (after `EVENT lagged` and `EVENT state`). On a `frame_id` gap, a
viewer requests `Op::Repaint` to resynchronize.

### `FRAME_ACK` (client → daemon) (1.14, 1.16)

Fire-and-forget binary frame (`ty = 0x04`, `stream` = handle; named `CREDIT` in 1.14–1.15,
bit-identical on the wire) acknowledging live `CELLS` frames on a `mode: "cells"` subscription
so the daemon can advance its in-flight sliding window:

```
offset  size  type  field
0       2     u16   count  number of live CELLS frames acknowledged (>= 1, little-endian)
```

No reply is sent. A payload whose length is not 2 bytes or whose `count` is `0` is a protocol error
(`ERROR` `bad_frame`, connection closed). A valid `FRAME_ACK` for a handle that is not subscribed in
`mode: "cells"` on this connection (unknown, unsubscribed, `raw`, or `none`) is silently ignored.

Pacing rule (1.14; extended in 1.15 with IO sliding window `W = 3` and leading-edge `pace_hz`
token bucket, feature `pace`; renamed in 1.16 to `FRAME_ACK` / `CELLS_INFLIGHT_WINDOW`):

- **IO sliding window (`W = 3`, 1.15/1.16):** each `(terminal, cells subscriber)` tracks its open
  in-flight window slots `cells_inflight_window` (`0..=3`, `CELLS_INFLIGHT_WINDOW = 3`), starting
  at `3` at `subscribe`, and reset to `3` (after discarding any stale queued `FRAME_ACK` counts) on
  unsuspend and ahead of a lag-resync `FULL`. Incoming `FRAME_ACK(count)` adds `count` into
  `cells_inflight_window` capped at `3` (`cells_inflight_window.saturating_add(count).min(3)`).
  Every live non-`VIEW` `CELLS` frame sent — paced deltas/FULLs and forced FULLs alike (`subscribe`,
  `repaint`, `view` back to live, `resize`, lag resync, `unsuspend`, and the final screen before
  `exit`/`closed`) — decrements `cells_inflight_window` via `saturating_sub(1)`. Forced frames do
  not *wait* for window room or tokens, but they still consume both; `VIEW` (`FULL | VIEW`) replies
  leave both `cells_inflight_window` and the token bucket untouched.
- **Leading-edge token bucket (`pace_hz`, 1.15):** each `mode: "cells"` subscription holds a
  continuous token bucket with burst capacity `3.0` (starting full at `3.0`, reset to `3.0` on
  unsuspend and lag resync), refilling continuously at `pace_hz` tokens/sec (`1..=1000`, default
  `60`, adjustable live via [`set_pace`](#set_pace-115)) capped at `3.0`. Every live non-`VIEW`
  `CELLS` frame sent deducts `1.0` token floored at `0.0`. Idle keystrokes and rapid bursts up to
  three updates flush immediately at `0 ms` with zero extra round trip; sustained output floods are
  capped cleanly at `pace_hz`, coalescing intermediate VT mutations inside `libghostty-vt`.
- **Flush eligibility and zero idle wakeups:** a paced live `CELLS` frame flushes when
  `!suspended && has_pending && cells_inflight_window > 0 && pace_tokens >= 1.0 && !sync_holding`.
  When `cells_inflight_window == 0` or `pace_tokens < 1.0`, changes accumulate in the terminal's
  per-row generations without running `RenderState::update`. The terminal's poll timeout folds the
  earliest token-bucket deadline only while an unsuspended live cells subscriber has
  `has_pending && cells_inflight_window > 0 && pace_tokens < 1.0 && !sync_holding`, producing zero
  idle wakeups when the screen is quiet or window-stalled.
- **Synchronized output (`DECSET 2026`):** while `Mode::SYNC_OUTPUT` is active (observed at PTY
  read boundaries), the daemon holds paced `CELLS` frames up to a 1 s safety bound so half-drawn
  frames spend neither window slots nor tokens. If the 1 s bound expires while `SYNC_OUTPUT` is
  still set, the daemon releases the frame — and subsequent frames until `?2026l` clears the mode
  — with `SYNC_ACTIVE = 0` (the daemon has decided to show them, so clients do not hold them a
  second time). Forced `FULL` frames sent while the hold is still active (before the bound) still
  reflect `SYNC_OUTPUT`; the final screen before `exit`/`closed` (sent with `SYNC_ACTIVE = 0`) and
  all `EVENT` frames are never held.
- **Rollout gate:** a `subscribe` with `mode: "cells"` on a connection whose `HELLO.proto` was
  below `[1, 14]` is refused with `unsupported` and a message naming `1.14` to prompt a client
  upgrade. Keeping the `[1, 14]` floor in 1.15 and 1.16 (with bit-identical `0x04` wire framing)
  lets daemons and clients roll out in either order with zero downtime. `mode: "raw"` and
  `mode: "none"` subscriptions are unaffected.

## Events

`EVENT` frames carry `{"ev": "<name>", ...}` with `stream` = the handle. Events reach
every subscriber of the terminal, including `mode: "none"`, in order with its
`OUTPUT`. (1.1) An event on stream 0 belongs to the connection, not a terminal (`status`; (1.8)
`terminal`, `terminals_lagged`, `namespace`).

| `ev` | fields | when |
|---|---|---|
| `state` | `ver`, `generation`, `created_at`, `cols`, `rows`, `modes`, `title`, `pwd`, `owner` (`OwnerInfo` or `null`), `last_writer` (`WriterInfo` or `null`), `you` (`{"conn", "role", "transient", "lease"?, "viewport"?, "suspended"}`), optional `reason` | (1.10, feature `state_table`) atomic per-terminal state snapshot for handles that subscribed with `state_events: true`, replacing `owner`, `role`, `size`, `writer`, `modes`, `title`, and `pwd` on that handle (`bell`, (1.12) `clipboard` on `mode: "cells"`, `lagged`, `exit`, `closed`, and `error` still flow). `ver` starts at 1 per terminal per brain (resets on brain restart/upgrade) and increments strictly monotonically on every state mutation; pair with `(WELCOME.instance, generation)` and apply iff `(generation, ver) > seen_ver`. Terminal-wide changes (`cols`/`rows`, `owner`, `last_writer`, `modes`, `title`, `pwd`, `exit`) emit to every opted-in subscriber; per-subscriber `you`-only changes (`viewport`, and `suspended` when supported) also increment `ver` but emit only to the affected subscriber, so `ver` is non-dense for any given subscriber. `you.lease` is present only on the active transient lessee's own event. Always queued strictly ahead of any `REPAINT` or `OUTPUT` at the new state (including on `subscribe`, `resize`, and lag resync). `reason` is a closed enum when present: `"upgrade"`, `"take"`, `"release"`, `"recall"`, or `"exit"` (unknown future values must be ignored by clients) |
| `size` | `cols`, `rows`, `seq` | the owner resized; bytes from `seq` on are at the new size |
| `title` | `title` | the program set its title (OSC 0 or 2); also sent when you subscribe |
| `modes` | `alt`, `mouse`, `mouse_sgr`, `bracketed_paste`, `app_cursor`, `focus` (all bool), plus (1.11) optional `mouse_tracking` (`"x10"`, `"normal"`, `"button"`, `"any"`), `mouse_format` (`"utf8"`, `"sgr"`, `"urxvt"`, `"sgr_pixels"`), and `kitty_keyboard` (`1..=31`) | any of these changed; also sent when you subscribe and after a resync. `mouse` is true when the program asked for any mouse reporting (9, 1000, 1002 or 1003); `mouse_tracking`, `mouse_format`, and `kitty_keyboard` are omitted when off / classic X10 / 0 |
| `bell` | | the program rang the bell: one event for the BELs in one read of its output, however many. A nudge, not state: it reaches who is subscribed then, and is not kept for a later subscriber |
| `clipboard` | `selection`, `text` | (1.12, feature `clipboard`) write-only clipboard update from the program (e.g. OSC 52), delivered only to unsuspended `mode: "cells"` subscribers (`raw` subscribers already receive the raw OSC 52 write bytes in `OUTPUT`). `selection` names the target (`"c"` standard clipboard, `"p"` primary, `"s"` selection); `text` is decoded UTF-8 of at most 1 MiB (`1,048,576` bytes), or `""` for an explicit clear (`OSC 52 ; <sel> ; ST`). Clipboard read queries (`OSC 52 ; ... ; ?`) are never answered or emitted; invalid base64, invalid UTF-8, and payloads over 1 MiB are safely ignored. Not sticky state: it reaches who is subscribed then and is not replayed to later subscribers |
| `pwd` | `pwd` | the program reported its directory (OSC 7); also sent when you subscribe |
| `role` | `role`, optional `reason` | your role changed (another client took ownership, or (1.9) `release`/reinstatement, or an upgrade cut ending a transient lease, which carries `"reason": "upgrade"`; `reason` is omitted on other transitions and ignored by 1.8 clients) |
| `owner` | `owner` (`{"conn", "client", "transient"}` or `null`), `owner_seq`, optional `reason` | (1.9, feature `owner_meta`) ownership changed (including transient take, release, EOF restore/reinstatement, recall, and upgrade cut), always strictly before the `size` event of the same change; also sent when you subscribe and after a lag resync (without incrementing `owner_seq`). `owner_seq` is per terminal instance, starting at 1 per brain, and increments once per observable ownership transition before the reply or event reporting it (unchanged on no-op self re-take and `resize`). Because both `WELCOME.conn` and `owner_seq` restart in a new brain, and a terminal `id` that exits and is recreated with `create` starts again at 1 in the same `WELCOME.generation`, clients compare `(WELCOME.generation, owner_seq)` only within one subscription of one terminal and reset it on `closed` or `exit`, or on a new `subscribe`. Lossy streams (such as `watch`) can drop `owner` events while lagging and then receive the current state on resync, so `owner_seq` may skip values or repeat the latest one; clients treat an equal `owner_seq` as idempotent and never require contiguity. `reason` is `"upgrade"` only when a transient lease ends at an upgrade cut, and omitted otherwise |
| `writer` | `writer` (`{"conn", "client"}` or `null`) | (1.9, feature `writer_meta`) edge-triggered last interactive writer: sent when a different connection writes (`INPUT`, `key`, `paste`, or non-wheel `mouse` press; not focus-only `\x1b[I`/`\x1b[O`, wheel, or daemon query replies), and as `null` when that writer unsubscribes, disconnects or the terminal closes (before `exit`/`closed`); no decay timer and no rate limit; also sent as current state (`WriterInfo` or `null`) on subscribe and after a lag resync |
| `lagged` | `dropped` (bytes), `seq` | you fell behind and were resynced (see [Flow control](#flow-control)) |
| `exit` | `code` or `signal`, `seq`, optional `ver` | the program exited; `seq` is the end of its output. `code` is its exit status; `signal`, the name of the signal that ended it, without `SIG` (`"HUP"`). Only the one that applies is present; the other is absent, not `null`. Both are absent if termd couldn't learn the status. (1.10) Carries the terminal's final `ver` for `state_events: true` handles (omitted otherwise) |
| `closed` | optional `ver` | the terminal is gone; the handle is dead. Always last. (1.10) Carries the terminal's final `ver` for `state_events: true` handles (omitted otherwise) |
| `error` | `code`, `message` | something with no reply went wrong: an `INPUT` refused (`not_subscribed`, `read_only`, `no_terminal`, or `input_full` when the program's input buffer is full), or the terminal failed inside termd (`panic`; `exit` and `closed` follow) |
| `status` | the status document | (1.1) on stream 0, to a connection that asked with `status_follow` |
| `upgrade_failed` | `message` | (1.1) on stream 0, to the connection that asked for an `upgrade` that did not happen |
| `terminal` | `change` (`created`, `exited`, `closed`), `id`, `handle`; with `created` the rest of the `list` entry, with `exited` `code` or `signal` and `seq` | (1.8) on stream 0, to a connection that asked with `terminals_follow`: a terminal was created, its program exited, it closed ([`terminals_follow`](#terminals_follow-terminals_unfollow-18)) |
| `terminals_lagged` | | (1.8) on stream 0: this `terminals_follow`er fell behind past the bound; no `terminal` events follow until it follows again |
| `namespace` | `exiting` (true), `exit_reason` | (1.8) on stream 0, to a `terminals_follow`er: the namespace is leaving; the connection closes after it ([A namespace that leaves](#a-namespace-that-leaves-16)) |

The `error` event's codes are the request codes above (`input_full`: the program hasn't read
its earlier input and the daemon's input buffer for it is full, so this `INPUT` was dropped
whole; `busy`: an `INPUT` dropped during an upgrade's handoff) plus one of its own:

| code | meaning |
|---|---|
| `panic` | the terminal failed inside termd and is closing |

Events are for whoever is subscribed when they happen. What happened before a subscription
began reaches it only as state: a new subscriber is told the terminal's `modes`, `title`, `pwd`,
(1.9) `owner` and `writer` ([`subscribe`](#subscribe)), and nothing of what came and went, so a bell
a program rings between its `create` and the first `subscribe` is heard by nobody (`create` does not
subscribe).

(1.9) `owner`, `writer`, and `role` (with `reason`) event payloads (one per line):

```json
{"ev": "owner", "owner": {"conn": 12, "client": "example-client/1.0", "transient": true}, "owner_seq": 3}
{"ev": "owner", "owner": null, "owner_seq": 4}
{"ev": "owner", "owner": null, "owner_seq": 5, "reason": "upgrade"}
{"ev": "writer", "writer": {"conn": 12, "client": "example-client/1.0"}}
{"ev": "writer", "writer": null}
{"ev": "role", "role": "attach", "reason": "upgrade"}
```

(1.10) `state`, `exit` (with `ver`), and `closed` (with `ver`) event payloads for a `state_events: true` handle (one per line):

```json
{"ev": "state", "ver": 4, "generation": 2, "created_at": 1794480000123, "cols": 120, "rows": 40, "modes": {"alt": false, "mouse": false, "mouse_sgr": false, "bracketed_paste": true, "app_cursor": false, "focus": false}, "title": "vim", "pwd": "/srv/src", "owner": {"conn": 12, "client": "example-client/1.0", "transient": true}, "last_writer": {"conn": 12, "client": "example-client/1.0"}, "you": {"conn": 12, "role": "own", "transient": true, "lease": "0123456789abcdef0123456789abcdef", "viewport": {"cols": 120, "rows": 40}, "suspended": false}, "reason": "take"}
{"ev": "exit", "code": 0, "seq": 18211, "ver": 5}
{"ev": "closed", "ver": 5}
```

(1.12) `clipboard` event payloads for a `mode: "cells"` handle (write and explicit clear, one per line):

```json
{"ev": "clipboard", "selection": "c", "text": "hello"}
{"ev": "clipboard", "selection": "p", "text": ""}
```

Clients must ignore events they don't know.

The title, alternate screen and mouse modes also travel inside the raw bytes. A raw
client that runs an emulator can read them from there. The events serve clients that
don't (a client listing terminals, a status line).

## Terminal queries are termd's to answer

Programs ask their terminal questions: device attributes (`CSI c`, `CSI > c`), cursor
position (`CSI 6 n`), mode state (`CSI ? Ps $ p`), colours (`OSC 10/11/12 ; ?`), window
size (`CSI 18 t`), version (`CSI > q`). termd's emulator answers each one directly into
the PTY, once, the moment it parses the query. It answers colour queries with the
`colors` given at `create` (or the daemon's defaults).

The queries still pass through to raw subscribers, because raw output is the PTY's
bytes unchanged. So:

- **A client must never send its emulator's answers as `INPUT`.** If your emulator
  generates replies, drop them; the program already has its answer, and a second one
  arrives as stray keystrokes.
- **A client that hands raw output to a real terminal** (a `g3d attach` in Ghostty)
  can't tell that terminal's replies from typing. It must remove query sequences from
  the bytes before writing them to its terminal. `g3d-wire` provides that filter.

## Flow control

termd never lets one slow subscriber stall a terminal or the other subscribers, or grow
the daemon. Each subscription has a queue of the frames termd has yet to write to it:
`OUTPUT`, `REPAINT` and events alike.

- **`flow: "lossy"`** (the default for `watch` and `attach`): when a droppable frame would take a
  subscriber's non-empty droppable queue past 4 MiB, the subscriber **lags** (keep frames such as
  `lagged`, initial/unsuspend/resync `state`, `role`, `exit`, `closed`, and `error` do not count
  toward the droppable byte check, so an empty data queue always accepts a single large `REPAINT`
  or `CELLS`, including a repaint with `history_rows`). termd drops its queued `OUTPUT`,
  `REPAINT`, `CELLS`, `title`, `modes`, `pwd`, `size`, (1.9) `owner`, `writer`, (1.10) routine `state`,
  `bell`, and (1.12) `clipboard` frames (never `role`, `lagged`, `exit`, `closed`, `error`, or (1.10) initial / unsuspend /
  resync / final `exit`-reason `state`) and queues nothing more for it until it has read everything still on its way. Then it
  **resyncs**, in this order:
  1. one `lagged` event. Its `seq` is the current `seq`, where output resumes. `dropped`
     is the number of `OUTPUT` bytes you did not get: `seq` minus the end of the last
     `OUTPUT` you got (0 for `mode: "none"` and for a subscriber scrolled back with `view`,
     which get no output; for `mode: "cells"` (1.14), the wire bytes of dropped `CELLS`
     frames — `0` when only events overflowed the queue, since window-held output is held
     rather than dropped);
  2. (1.10) for `state_events: true` handles: one `EVENT state` (marked keep) at the current `ver`
     (no `ver` increment), strictly ahead of a `REPAINT` (for `mode: "raw"`) or a `CELLS` (`FULL`,
     or `FULL | VIEW` if scrolled back, for `mode: "cells"`) at that `seq`. Because resync restates
     the full snapshot at the current `ver`, dropping intermediate routine `EVENT state` frames
     during lag loses no state.
  3. for legacy (`state_events: false`) handles: with `mode: "raw"`, a `REPAINT` at that `seq` (a
     view repaint if you are scrolled back); with `mode: "cells"`, a `CELLS` (`FULL`, or `FULL | VIEW`
     if scrolled back) at that `seq`; with `mode: "none"`, a `size` event; then the state
     events, as at subscribe: `modes`, then `title` and `pwd` when set, then (1.9) `owner` and
     `writer`.

  Your screen and state are right again; only the dropped bytes' scrollback is missing
  from your emulator. Each lag ends in exactly one `lagged`. A subscriber that keeps
  falling behind lags again, each time with its own `lagged` and repaint.
- **`flow: "block"`** (the default for `own` in `mode: "raw"` and `mode: "none"`): when the owner's queue passes 1 MiB,
  termd stops reading the PTY until it drains below 256 KiB. The program blocks on its
  writes, as it would with a slow real terminal, and nothing is dropped. Other
  subscribers keep their own lossy queues. An owner that stops reading holds the program
  back until it reads again, unsubscribes, or someone `take`s the terminal (which makes
  it lossy).
- **`mode: "cells"` (1.14/1.15/1.16)** is always latest-wins and paced by an IO sliding window (`W = 3`,
  [`FRAME_ACK`](#frame_ack-client--daemon-114-116)) plus a leading-edge `pace_hz` token bucket
  ([`set_pace`](#set_pace-115)) regardless of role (`watch`, `attach`, or `own`): a cells
  subscriber never pauses reading the PTY, defaults to `"lossy"`, and refuses an explicit
  `flow: "block"` with `bad_request`. The 4 MiB lossy queue limit remains as a safety backstop for
  wedged sockets (for instance under an `EVENT` flood).

The queues are per subscription; the socket is per connection. Frames of every subscription on
one connection are written in the order they were queued, so a connection that is slow to read
delays all of its terminals together, and several blocked floods on it (each may hold its 1 MiB)
go out ahead of a quiet terminal's next frame. A client that wants its terminals independent of
each other gives each its own connection (`g3d attach` and `watch` each have one), and an owner that
would rather drop than be held back subscribes `flow: "lossy"`: owning the size doesn't require
`block`.

## Restarts (1.1)

A namespace is two processes: a small **holder** that keeps every terminal's program and PTY alive
and owns the listening socket, and the **brain** that speaks this protocol. The brain can restart
(it crashed, or `upgrade` replaced it) while every terminal keeps running. Its connections close;
the socket does not. A client that wants to ride a restart:

1. **When to reconnect.** On `ERROR` `restart`: at once, after a random delay of up to 100 ms. On a
   connection that just closed: with backoff, 100 ms doubling to 2 s, for as long as you are
   willing to wait (`g3d` waits 30 s, `--reconnect-window`).
2. **What `connect` says.** While the holder lives, `connect` succeeds even before a brain is
   accepting; `HELLO` is answered when one is. `ENOENT` or `ECONNREFUSED` means no holder: the
   namespace and every terminal in it are gone; so is `ECONNRESET` on a connection that raced in
   just as the namespace left (its socket is removed first, so this window is milliseconds). (1.6)
   A connection that ended with `ERROR` `exiting` needs no `connect` to learn it: the namespace
   left on purpose ([below](#a-namespace-that-leaves-16)). (1.6) `ERROR` `no_descriptors` is
   not a restart either: the daemon is serving, at its open-file limit, and could not take one
   more connection; the terminals are where they were. `ERROR` `brain_failed` means the holder is alive
   (so are the programs, frozen once they fill their output buffers) but no brain is running; its
   `message` says why. It may arrive before your `HELLO` is read ([Handshake](#handshake)): read
   it even if writing `HELLO` failed, and don't count it as a dropped connection. Retry slowly
   or tell a person.
3. **Same namespace?** Compare `WELCOME.instance` with the one you had. If it is the same, your
   terminals may still exist: `subscribe` again by `id` (not `create` with `if_exists: "adopt"`,
   which would start a new program if the terminal ended meanwhile). The `REPAINT` brings your
   screen back; `no_terminal` means that terminal ended. A different `instance` is a new namespace.
4. **Input is at most once.** Don't resend `INPUT` you sent before the connection closed: it may
   or may not have reached the program, and a repeated command line is worse than a lost key.
5. **Unknown is not empty.** Until a brain answers, you don't know which terminals exist. Don't
   forget terminals on the strength of an empty answer you didn't get.

After a planned restart (`upgrade`), each terminal continues exactly: `seq` resumes where it was
and nothing was skipped. After a crash, each terminal's screen comes back from a snapshot the
daemon saved a few seconds earlier (or blank, when none fits), the program is sent `SIGWINCH` so
it redraws, and `seq` resumes past every byte the crashed brain read, so it never repeats. Output
the crashed brain read but never saved is missing from screens and history; the status document
counts it (`unseen`, `restored`).

## A namespace that leaves (1.6)

A namespace ends on purpose in three ways: `stop`, `SIGTERM` to its holder, and the idle exit
([Transport](#transport)). From the moment it starts leaving it creates nothing: a `create`
answers `busy` (one already running finishes first, and its terminal ends with the rest). Its
terminals are ended next, so their subscribers get `exit` and `closed` as for any terminal; that
takes as long as the slowest program takes to end by the close rule ([`kill`](#kill)). Then every
connection is told and closed:

- a connection that follows the status document gets its last document, `daemon.exiting: true`
  with `daemon.exit_reason` ([`status_follow`](#status_follow-status_unfollow-11));
- (1.8) a connection that follows the set of terminals gets `closed` for any terminal still in its
  set, then `{"ev": "namespace", "exiting": true, "exit_reason": "…"}`
  ([`terminals_follow`](#terminals_follow-terminals_unfollow-18)); one that follows both gets that
  event, then its last document;
- every other connection gets `ERROR` `{"code": "exiting", "message": "…"}`, after everything
  already on its way to it. The message names the same reason in parentheses: `the namespace is
  leaving (stop): …`.

The reason is one of three words, the same in every place:

| `exit_reason` | the namespace left because |
|---|---|
| `"stop"` | a client asked ([`stop`](#stop)) |
| `"sigterm"` | its holder was sent `SIGTERM` |
| `"idle"` | the idle rule: no terminals, no leftovers and no connections but followers (of the status document, (1.8) of the set of terminals) for the idle time ([Transport](#transport)) |

A client matches the word and treats one it doesn't know as "left on purpose": a later minor may
add a reason.

`exiting` means the opposite of `restart`: there is nothing to reconnect to. The socket is
removed as the `ERROR` goes out (a `connect` a moment later finds `ENOENT`), every terminal has
ended, and a new daemon may take the name at once, with a new `instance`. A client that sees a connection close
with neither `exiting` nor `restart` (a bare end of file, a reset) is looking at a crash or a
kill, and follows [Restarts](#restarts-11). A daemon from before 1.6 closes without the `ERROR`;
there a `connect` answering `ENOENT` is how a client learns the same thing.

## Errors and closing

A malformed frame gets `ERROR` `{"code": "...", "message": "..."}` and the daemon closes
the connection:

| code | when |
|---|---|
| `bad_frame` | `len` under 8; an unknown frame type; a control payload that isn't one JSON object; a `REQUEST` without an integer `req`; any frame but `HELLO` before `WELCOME`; a second `HELLO`; (1.14/1.16) a `FRAME_ACK` payload that is not 2 bytes or has `count` 0 |
| `too_large` | `len` over `max_frame` |
| `version` | `HELLO` with a different major |
| `auth` | the peer is another user |
| `restart` | (1.1) the daemon's engine is being replaced on purpose; reconnect now ([Restarts](#restarts-11)) |
| `brain_failed` | (1.1) the holder answered because no brain is running; `message` says why and where the log is |
| `exiting` | (1.6) the namespace is leaving on purpose (`stop`, the holder's `SIGTERM`, idle exit; `message` names which, as `daemon.exit_reason` does): its terminals are ended and nothing will listen here; don't reconnect ([A namespace that leaves](#a-namespace-that-leaves-16)) |
| `no_descriptors` | (1.6) the daemon is at its open-file limit and has no descriptor for this connection. It is sent at once, before `HELLO` is read (like `brain_failed`: read it even if writing `HELLO` failed), and nothing else changed: the daemon's terminals and its other connections go on. `message` has the limit and what holds it (connections, terminals). Try again later, with backoff: a connection or a terminal that closes frees one |

Request-level failures are `REPLY` errors and the connection stays.

When a terminal's program exits, its subscribers get the last `OUTPUT`, then `exit`,
then `closed`. A client should close its connection when it is done. A connection
closing never affects terminals: they keep running for the next client.

## Example: one session, byte by byte

A client connects, creates a shell, subscribes, sees the prompt `$ `, and types `ls`.

`HELLO` (client → daemon):

```
0000  2e 00 00 00 01 00 00 00 00 00 00 00 7b 22 70 72   ............{"pr
0010  6f 74 6f 22 3a 5b 31 2c 30 5d 2c 22 63 6c 69 65   oto":[1,0],"clie
0020  6e 74 22 3a 22 65 78 61 6d 70 6c 65 2f 30 2e 31   nt":"example/0.1
0030  22 7d                                             "}
```

`len` = `0x2e` = 46 = 8 header bytes after `len` + 38 bytes of JSON. Type `0x01`, flags
0, reserved 0, stream 0.

`WELCOME` (daemon → client; a 1.0 daemon's: a 1.1 `WELCOME` adds fields, which a 1.0 client
ignores):

```
0000  96 00 00 00 81 00 00 00 00 00 00 00 7b 22 70 72   ............{"pr
0010  6f 74 6f 22 3a 5b 31 2c 30 5d 2c 22 64 61 65 6d   oto":[1,0],"daem
0020  6f 6e 22 3a 22 67 33 64 2d 74 65 72 6d 64 2f 30   on":"g3d-termd/0
0030  2e 31 2e 30 22 2c 22 65 6e 67 69 6e 65 22 3a 22   .1.0","engine":"
0040  6c 69 62 67 68 6f 73 74 74 79 2d 76 74 2f 31 2e   libghostty-vt/1.
0050  30 2e 31 22 2c 22 6e 73 22 3a 22 74 65 73 74 22   0.1","ns":"test"
0060  2c 22 66 65 61 74 75 72 65 73 22 3a 5b 22 72 61   ,"features":["ra
0070  77 22 2c 22 76 69 65 77 22 2c 22 63 61 70 74 75   w","view","captu
0080  72 65 22 5d 2c 22 6d 61 78 5f 66 72 61 6d 65 22   re"],"max_frame"
0090  3a 31 36 37 37 37 32 31 36 7d                     :16777216}
```

`REQUEST` `create`:

```
0000  52 00 00 00 02 00 00 00 00 00 00 00 7b 22 72 65   R...........{"re
0010  71 22 3a 31 2c 22 6f 70 22 3a 22 63 72 65 61 74   q":1,"op":"creat
0020  65 22 2c 22 69 64 22 3a 22 74 31 22 2c 22 61 72   e","id":"t1","ar
0030  67 76 22 3a 5b 22 62 61 73 68 22 2c 22 2d 6c 22   gv":["bash","-l"
0040  5d 2c 22 63 6f 6c 73 22 3a 38 30 2c 22 72 6f 77   ],"cols":80,"row
0050  73 22 3a 32 34 7d                                 s":24}
```

`REPLY`: `{"req":1,"ok":true,"id":"t1","handle":7,"pid":41234,"created":true,"cols":80,"rows":24}`.

By now bash has printed `$ ` (2 bytes, positions 0 and 1). The client subscribes with
`{"req":2,"op":"subscribe","id":"t1","mode":"raw","role":"attach"}` and gets its
`REPLY`, stream 0, cutting at `seq` 2:

```
0000  52 00 00 00 82 00 00 00 00 00 00 00 7b 22 72 65   R...........{"re
0010  71 22 3a 32 2c 22 6f 6b 22 3a 74 72 75 65 2c 22   q":2,"ok":true,"
0020  68 61 6e 64 6c 65 22 3a 37 2c 22 72 6f 6c 65 22   handle":7,"role"
0030  3a 22 61 74 74 61 63 68 22 2c 22 73 65 71 22 3a   :"attach","seq":
0040  32 2c 22 63 6f 6c 73 22 3a 38 30 2c 22 72 6f 77   2,"cols":80,"row
0050  73 22 3a 32 34 7d                                 s":24}
```

Then a `REPAINT` on stream 7: `seq` = 2, cols = 80 (`50 00`), rows = 24 (`18 00`),
flags = 0, then the VT bytes (shortened here to the soft reset, home, clear and the
prompt; a real repaint carries the whole screen and modes):

```
0000  25 00 00 00 85 00 00 00 07 00 00 00 02 00 00 00   %...............
0010  00 00 00 00 50 00 18 00 00 00 00 00 1b 5b 21 70   ....P........[!p
0020  1b 5b 48 1b 5b 32 4a 24 20                        .[H.[2J$
```

The client types `l`, `s`, Enter. One `INPUT` frame, stream 7:

```
0000  0b 00 00 00 03 00 00 00 07 00 00 00 6c 73 0d      ............ls.
```

bash echoes it. `OUTPUT` on stream 7, `seq` 2 (`02 00 00 00 00 00 00 00`), bytes
`l s \r \n`:

```
0000  14 00 00 00 83 00 00 00 07 00 00 00 02 00 00 00   ................
0010  00 00 00 00 6c 73 0d 0a                           ....ls..
```

The next `OUTPUT` will have `seq` 6. Later the owner resizes and every subscriber gets an
`EVENT` on stream 7:

```
0000  35 00 00 00 84 00 00 00 07 00 00 00 7b 22 65 76   5...........{"ev
0010  22 3a 22 73 69 7a 65 22 2c 22 63 6f 6c 73 22 3a   ":"size","cols":
0020  31 30 30 2c 22 72 6f 77 73 22 3a 33 30 2c 22 73   100,"rows":30,"s
0030  65 71 22 3a 34 30 39 36 7d                        eq":4096}
```

A client speaking a future major gets this `ERROR` and a closed socket:

```
0000  49 00 00 00 ff 00 00 00 00 00 00 00 7b 22 63 6f   I...........{"co
0010  64 65 22 3a 22 76 65 72 73 69 6f 6e 22 2c 22 6d   de":"version","m
0020  65 73 73 61 67 65 22 3a 22 64 61 65 6d 6f 6e 20   essage":"daemon
0030  73 70 65 61 6b 73 20 31 2e 78 3b 20 63 6c 69 65   speaks 1.x; clie
0040  6e 74 20 73 65 6e 74 20 32 2e 30 22 7d            nt sent 2.0"}
```

(1.11) A `mode: "cells"` subscriber receives `CELLS` (`0x86`) instead of `REPAINT` and `OUTPUT`.
Initial `FULL` frame on stream 7 (`seq` = 2, `frame_id` = 1, 80×24, cursor visible block at (2, 0),
row 0 = `"$ "` in the default style):

```
0000  58 00 00 00 86 00 00 00 07 00 00 00 02 00 00 00   X...............
0010  00 00 00 00 01 00 00 00 00 00 00 00 50 00 18 00   ............P...
0020  01 00 00 00 02 00 00 00 01 01 01 00 01 00 00 00   ................
0030  00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00   ................
0040  00 00 00 00 02 00 00 00 24 00 00 00 00 00 01 00   ........$.......
0050  20 00 00 00 00 00 01 00 00 00 00 00                ...........
```

Delta `CELLS` frame on stream 7 (`seq` = 6, `frame_id` = 2, 80×24, `HAS_SCROLL | HAS_COLORS | HAS_HYPERLINKS`,
visible bar cursor at (0, 23), scroll `[0, 24)` `delta` = -1, OSC 12 cursor `#112233`, OSC 4 palette
entry 1 `#ff0000`, 2 styles, row 23 = `"hi"` (bold palette 1, linked to `https://example.org`) +
cluster `"e\u0301"`):

```
0000  b4 00 00 00 86 00 00 00 07 00 00 00 06 00 00 00   ................
0010  00 00 00 00 02 00 00 00 00 00 00 00 50 00 18 00   ............P...
0020  38 00 00 00 00 00 17 00 09 01 01 00 00 00 18 00   8...............
0030  ff ff 00 00 00 00 00 00 00 00 00 00 02 11 22 33   .............."3
0040  01 00 00 00 01 ff 00 00 02 00 00 00 00 00 00 00   ................
0050  00 00 00 00 00 00 00 00 00 00 00 00 01 01 00 00   ................
0060  00 00 00 00 00 00 00 00 01 00 00 00 17 00 00 00   ................
0070  03 00 00 00 68 00 00 00 01 00 01 00 69 00 00 00   ....h.......i...
0080  01 00 01 00 00 00 11 00 00 00 01 00 01 00 00 00   ................
0090  03 00 65 cc 81 01 00 13 00 68 74 74 70 73 3a 2f   ..e......https:/
00a0  2f 65 78 61 6d 70 6c 65 2e 6f 72 67 01 00 00 00   /example.org....
00b0  17 00 00 00 02 00 00 00                           ........
```

(1.12) When the program writes to the clipboard (e.g. `ESC ] 52 ; c ; aGk= BEL`), a `mode: "cells"`
subscriber receives an `EVENT` `clipboard` on stream 7:

```
0000  36 00 00 00 84 00 00 00 07 00 00 00 7b 22 65 76   6...........{"ev
0010  22 3a 22 63 6c 69 70 62 6f 61 72 64 22 2c 22 73   ":"clipboard","s
0020  65 6c 65 63 74 69 6f 6e 22 3a 22 63 22 2c 22 74   election":"c","t
0030  65 78 74 22 3a 22 68 69 22 7d                     ext":"hi"}
```

(1.14/1.15/1.16) After reading a `CELLS` frame on stream 7, the client acknowledges it to replenish
its in-flight sliding window with a `FRAME_ACK` frame (`count` = 1; batched IO acks may send
`count` > 1, capped at `W = 3`):

```
0000  0a 00 00 00 04 00 00 00 07 00 00 00 01 00         ..............
```

(1.15) Updating handle 7's leading-edge `pace_hz` cap to 120 Hz (`REQUEST` `set_pace`):

```
0000  36 00 00 00 02 00 00 00 00 00 00 00 7b 22 72 65   6...........{"re
0010  71 22 3a 33 31 2c 22 6f 70 22 3a 22 73 65 74 5f   q":31,"op":"set_
0020  70 61 63 65 22 2c 22 68 61 6e 64 6c 65 22 3a 37   pace","handle":7
0030  2c 22 68 7a 22 3a 31 32 30 7d                     ,"hz":120}
```

## A minimal client

This Python 3 client (standard library only) lists terminals, then watches one and
prints its output. It is the whole of a read-only client.

```python
import json, socket, struct, sys

def send(sock, ftype, payload, stream=0):
    sock.sendall(struct.pack('<IBBHI', 8 + len(payload), ftype, 0, 0, stream) + payload)

def recv(sock):
    def exactly(n):
        buf = b''
        while len(buf) < n:
            chunk = sock.recv(n - len(buf))
            if not chunk:
                raise EOFError('daemon closed the connection')
            buf += chunk
        return buf
    (length,) = struct.unpack('<I', exactly(4))
    ftype, _flags, _res, stream = struct.unpack('<BBHI', exactly(8))
    return ftype, stream, exactly(length - 8)

def request(sock, req, **fields):
    send(sock, 0x02, json.dumps({'req': req, **fields}).encode())
    while True:
        ftype, stream, payload = recv(sock)
        if ftype == 0x82:
            reply = json.loads(payload)
            if reply['req'] == req:
                return reply

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(sys.argv[1])
try:
    send(sock, 0x01, json.dumps({'proto': [1, 0], 'client': 'watch.py'}).encode())
except (BrokenPipeError, ConnectionResetError):
    pass                                    # the daemon answered first: read why
ftype, _, payload = recv(sock)
if ftype == 0xFF:                           # ERROR, e.g. brain_failed
    sys.exit('termd: ' + json.loads(payload)['message'])
assert ftype == 0x81, payload
print('terminals:', [t['id'] for t in request(sock, 1, op='list')['terminals']])
sub = request(sock, 2, op='subscribe', id=sys.argv[2], mode='raw', role='watch')
assert sub['ok'], sub
while True:
    ftype, stream, payload = recv(sock)
    if ftype == 0x85:                       # REPAINT: seq, cols, rows, flags, VT bytes
        sys.stdout.buffer.write(payload[16:])
    elif ftype == 0x83:                     # OUTPUT: seq, bytes
        sys.stdout.buffer.write(payload[8:])
    elif ftype == 0x84:                     # EVENT
        ev = json.loads(payload)
        if ev['ev'] == 'closed':
            break
    sys.stdout.buffer.flush()
```

Run it as `python3 watch.py <socket> <id>` in a terminal at least as big as the watched
one. It never sends `INPUT`, so it never forwards your terminal's query replies. An
interactive client would also put its terminal in raw mode, filter queries out of what it
writes, and send keystrokes as `INPUT`.

## Changing this protocol

- A new optional field, event, `op` or feature is a minor change. Add it, document it
  here, and list it in `WELCOME.features` when clients need to know.
- A client checks `features` before using anything newer than 1.0. A daemon answers an
  `op` it doesn't know with `unknown_op` and keeps the connection.
- Changing the meaning, type or default of an existing field, or the frame header, is a
  major change: a new `proto` major, refused by older peers at `HELLO`.
- Frame types `0x05`–`0x7F` (client → daemon) and `0x87`–`0xFE` (daemon → client) are
  free for future minors.

## Versions

- **1.16**: renames frame `0x04` from `CREDIT` to `FRAME_ACK` (`u16 count >= 1`, bit-identical on
  the wire) and renames the sliding-window constant/state to `CELLS_INFLIGHT_WINDOW` (`W = 3`) /
  `cells_inflight_window` to match fleet-wide sliding-window ack terminology. Keeps the `[1, 14]`
  minimum handshake gate for `mode: "cells"` so 1.15 and 1.16 peers interoperate with zero
  downtime during rollout.
- **1.15**: IO-level sliding-window `FRAME_ACK` (named `CREDIT` in 1.14–1.15, `W = 3`) and leading-edge `pace_hz` token-bucket
  pacing for `mode: "cells"` (feature `pace`, `set_pace` op, `subscribe.pace_hz` optional `1..=1000`
  default `60`; `0` or `> 1000` refused `bad_request` directing callers to `suspend` for `0 Hz`).
  Upgrades per-subscription ack pacing from 0/1 to a `0..=3` sliding window (`CELLS_INFLIGHT_WINDOW = 3`)
  accumulated atomically on `FRAME_ACK(count)` and decremented on every live non-`VIEW` `CELLS` frame
  (forced `FULL`s included; `VIEW` untouched; reset to `3` after discarding stale queued acks on
  unsuspend and lag resync), paired with a continuous token bucket (`CELLS_BURST = 3.0`) refilling
  at `pace_hz` so idle keystrokes and 3-frame bursts send at `0 ms` while sustained floods coalesce
  at `pace_hz` with zero idle wakeups. Keeps the `[1, 14]` minimum handshake check for `mode: "cells"`
  for zero-downtime daemon-first rollout.
- **1.14**: client-driven frame-ack pacing for `mode: "cells"` (frame `0x04`, named `CREDIT` in
  1.14–1.15 and `FRAME_ACK` from 1.16, announced by `proto: [1, 14]`, no new `features` token):
  0/1 window slot per `(terminal, cells subscriber)` starting at `1` on subscribe, unsuspend, and
  ahead of a lag-resync `FULL`, set to `1` by `FRAME_ACK` (`u16 count >= 1`; bad length or `0` is
  `ERROR bad_frame`; non-cells/unknown handles ignored), and cleared to `0` by every live `CELLS`
  frame sent (forced `FULL`s included; `VIEW` replies do not wait for window room). Single
  per-terminal per-row generation tracker with independent per-subscriber baselines so fast and
  slow viewers never clear each other's dirty rows; daemon-side `DECSET 2026` (`SYNC_OUTPUT`) hold
  bounded to 1 s for paced frames (clearing `SYNC_ACTIVE` to `0` once released or on the final exit
  screen), plus per-episode `USES_SYNC` (`0x0000_0080`) on a subscriber's live `CELLS` frame
  whenever a `DECSET 2026` update opened since the last live frame sent to that subscriber;
  `mode: "cells"` is always latest-wins (`flow: "lossy"`, never pauses the PTY, explicit
  `flow: "block"` refused `bad_request`, and `EVENT lagged.dropped` counts dropped `CELLS` wire
  bytes only); `Owner::run` polls per-subscription `FRAME_ACK` counters between PTY reads; and
  `subscribe` with `mode: "cells"` from a client announcing below `[1, 14]` is refused
  `unsupported` (raw and none modes stay compatible).

- **1.13**: terminal labels (feature `label`): `set_label` (`id`, `label`; `""` clears) sets the
  display name every client shows beside the fixed `id`, cleaned by termd (controls and bidi/format
  characters stripped, trimmed, at most 128 UTF-8 bytes) and kept across engine restarts and
  upgrades; `create`'s optional `label`; `label` on `list` and `terminals_follow` entries and status
  terminals (absent when none); and the `terminals_follow` change `labeled`. Additive: 1.12 and
  earlier clients ignore the field and the unknown change.
- **1.12**: write-only clipboard events (`EVENT clipboard` with `selection` and `text`, feature
  `clipboard`) for unsuspended `mode: "cells"` subscribers on program clipboard writes (OSC 52,
  bounded to 1 MiB decoded UTF-8; explicit empty clears emit `text: ""`; clipboard `?` queries
  remain blocked, and invalid base64, invalid UTF-8, or oversized payloads are safely ignored).
  Also normalizes legacy `key` encoding across host OSes so `Meta`/`Super` with printable `text`
  (without `Control`, whenever `Alt` would not ESC-prefix it, outside Kitty keyboard mode and
  `modifyOtherKeys 2`) produces no bytes on Linux as well as macOS. Additive: 1.11 and earlier
  clients ignore unknown `clipboard` events and keep `mode: "raw"` / `mode: "none"` unchanged.
- **1.11**: finished screen cells over `CELLS` (`0x86`, feature `cells`, `subscribe.mode = "cells"`),
  carrying semantic styles, dirty rows, optional `HAS_SCROLL` vertical shifts, optional OSC 4/10/11/12
  `ColorOverrides`, grapheme clusters, optional OSC 8 `HyperlinkSection`, `SYNC_ACTIVE` (DECSET 2026),
  and `REVERSE_VIDEO` (DECSCNM `?5h`). `FULL` frames deliver initial snapshots, resizes, `repaint`,
  `view` (`FULL | VIEW` in scrollback), unsuspend, and lossy lag recovery; `EVENT state` is always
  queued strictly ahead of `CELLS`. Also adds additive optional `mouse_tracking`, `mouse_format`, and
  `kitty_keyboard` fields to `Modes` (`EVENT modes` / `EVENT state`), omitted when off / classic X10 / 0.
  Additive: 1.10 and earlier clients keep `mode: "raw"` / `mode: "none"` unchanged and ignore unknown
  optional `Modes` fields.
- **1.10**: atomic per-terminal `EVENT state` snapshots opted into per handle with
  `subscribe.state_events` (feature `state_table`), ordered by a non-dense per-terminal monotonic
  `state_ver` (starting at 1 per brain, paired with `(WELCOME.instance, generation)`). Replaces
  `owner`, `role`, `size`, `writer`, `modes`, `title`, and `pwd` on opted-in handles while keeping
  `bell`, `lagged`, `exit` (with final `ver`), `closed` (with final `ver`), and `error`. Terminal-wide
  mutations emit to all unsuspended opted-in subscribers; `you`-only mutations (`viewport`,
  `suspended`) bump `ver` and emit only to the affected subscriber. Always queued strictly ahead of
  any `REPAINT` or `OUTPUT` at the new state (including `subscribe`, `resize`, unsuspend, and lag
  resync). Closed `reason` enum (`upgrade`, `take`, `release`, `recall`, `exit`). Also adds
  per-handle and connection-wide (`all: true`) `suspend` and `subscribe.suspended` (feature
  `suspend`): orthogonal handle/connection flags, zero routine frames while suspended (including
  deferred `EVENT state`), lossy flow control while preserving `role` and `lease`, and one keep
  `EVENT state` + `REPAINT` on unsuspend (remembering the largest pending `history_rows` requested
  via `subscribe` or `repaint` while suspended). Also adds optional `SubscribeReply.created_at`,
  `subscribe.last_created_at`, and optional
  `WireError.ended` (`{"at_ms", "exit"?}`) on `no_terminal`, backed by a holder-retained bounded
  in-memory close ring (default 256, `--ended-ring` clamped to at most 32768, nothing on disk)
  keyed by `(id, created_at)` for both natural exits and kills, surviving brain crash/upgrade and
  `upgrade --holder` (hold 2.4, holder record 1.1; holder reap authoritative over brain
  `finish(None)` placeholders; monotonic `created_at` allocator; pre-1.10 restored records lacking
  `created_at` receive one at restore; omitted `last_created_at` returns plain `no_terminal`;
  against an older hold-2.3 holder the brain's ring does not survive a brain restart until the
  holder is upgraded too).
  Additive: 1.9 and earlier clients never set `state_events`, `suspended`, or `last_created_at`,
  never send `suspend`, and receive the exact 1.9 event stream and `owner_seq` unchanged
  (`SubscribeReply.created_at` is also included on their `subscribe` replies as an additive JSON
  field ignored by clients that do not read it).
- **1.9**: vacant-only ownership checks (`if_vacant` on `subscribe` as `own` and `take`, checked
  before resizing, refusing with `owned` and `error.owner`, feature `take_if_vacant`); timerless
  transient leases (`transient` and `lease` on `subscribe` as `own` and `take`, returning `cols`,
  `rows`, `transient`, `generation` and `lease`, restoring `pre_lease_size` and reinstating
  `prior_owner` immediately on `release`, `unsubscribe`, EOF or upgrade cut, with same-generation
  `last_lease` recall invalidated by explicit `take`/`subscribe` as `own`/`resize`/`release`/close/
  generation bump, `restore_failed` in status `errors`, feature `transient_take`, plus recall-only
  `take {transient: true, lease, recall: true}` refusing `no_lease` without touching size/owner/
  events, feature `lease_recall`); `release` to
  demote an owner in place to `attach` (`lossy`) with optional `restore` (feature `release`);
  advisory per-subscriber `viewport` shown in `status` without resizing (feature `viewport`);
  `sync` (`{handle}` → `{ok, seq}`), ordered strictly behind earlier input and open streaming
  pastes on `mode: "none"` too without blocking the connection (feature `sync`); sanitized
  `HELLO.client` (128 UTF-8 bytes, controls/bidi/format stripped); `EVENT owner` (before `size`,
  plus subscribe/resync and `list`/`status`, feature `owner_meta`); optional `WELCOME.conn` (this
  connection's per-brain `ConnId`), per-terminal monotonic `owner_seq` (starting at 1 per brain,
  incremented once per observable ownership transition before the reply or event on `subscribe`,
  `take`, `release` replies and `EVENT owner`, unchanged on subscribe/resync state delivery, self
  re-take, and `resize`, compared with `WELCOME.generation` across upgrades), and optional
  `reason: "upgrade"` on `EVENT owner` at an upgrade cut (all gated on presence, no new feature);
  edge-triggered `EVENT writer`
  and `status.last_writer` without timers (feature `writer_meta`); and timerless `mouse_grab` with
  per-connection `last_cell` (feature `mouse_grab`). Additive: a 1.8 client never sends the new
  fields or ops and ignores the new events and fields, so it is served as before.
- **1.8**: the set of terminals followed as events: `terminals_follow` (the set, then a `terminal`
  event as each terminal is created, its program exits, it closes; nothing on an interval) and
  `terminals_unfollow`, the feature `terminals_follow`, the events `terminal`, `terminals_lagged`
  (a follower past the bound, 1 MiB by default) and `namespace` (a follower's notice that the
  namespace leaves, in place of `ERROR` `exiting`). A connection that only follows the set doesn't
  keep an empty namespace alive. Additive: a 1.7 client never asks for it and is served as before.
- **1.7**: `capture`'s `"grid"` format and the feature `capture_grid`: the cells as data, rows
  of style runs with their colours unresolved, the soft wraps and the cursor, and no control
  sequences, for a reader that draws the screen itself (`"vt"` is a replay program for a
  terminal of the same size). Additive: a 1.6 client never asks for it and is served as before.
- **1.6**: a namespace that leaves on purpose tells every connection: `ERROR` `exiting` to each
  that doesn't follow the status document (a follower already had `daemon.exiting`), and both say
  why: `daemon.exit_reason` (`"stop"`, `"sigterm"`, `"idle"`) in the follower's last document, the
  same word in the `ERROR`'s message. A daemon at its open-file limit says so: `ERROR`
  `no_descriptors` to a connection it has no descriptor for (it was dropped unanswered or left
  waiting, by system), and `too_many` for a `create` past what its next start could take back
  (such a namespace lost terminals at a restart). `create` answers `busy` in a namespace that is
  leaving. The status document's `saved_seq` is what the daemon's holder has confirmed it keeps,
  with the error `unsaved` when it could not. Additive: a 1.5 client reads an `ERROR` whose code
  it doesn't know and a closed connection, where it read a closed connection before, and ignores
  the new field; the new request codes are errors where there were other errors.
- **1.5**: a paste of any size: `paste`'s `more`, the feature `paste_stream`; a `paste` waits for
  room in the program's input buffer instead of failing `input_full`, and its reply waits with it.
  Process trees: `kill` ends a terminal's whole tree by the close rule (`SIGHUP`, then `SIGTERM`,
  then `SIGKILL`), and the status document's `daemon.trees`, `daemon.leftovers`, `daemon.closes`,
  `terminals[].processes` and the `killed` error say what runs and what a close reached. `upgrade`
  with `holder` replaces the holder in place (`daemon.holder.upgrades`). A streamed paste whose
  writer goes quiet ends at the paste timeout (`paste_timeout`), and the status document shows an
  open paste (`terminals[].paste`) and where a crash now would restore each terminal to
  (`terminals[].saved_seq`). Additive: a paste without
  `more` is the whole paste, as in 1.4, and a 1.4 client ignores the new fields.
- **1.4**: pointer events: the `mouse` op and the feature of the same name. Additive: a 1.3 client
  is served as before.
- **1.3**: `key`'s `option_as_alt` and the feature of the same name. Additive: a key without it is
  `"auto"`, and a 1.2 client is served as before but for an Alt that made a character, which
  encodes as Ghostty's default.
- **1.2**: key events and paste: the `key` and `paste` ops, the features of the same names,
  and the `unsafe_paste` code. Additive: a 1.1 client is served as before.
- **1.1** (the first release): `status`, `status_follow`, `status_unfollow`, `upgrade`; the
  `status` event; `WELCOME.instance`, `generation`, `holder`; `ERROR` `restart` and
  `brain_failed`; the `busy` code; `create.env_base` and the `argv`/`login`/`cwd` reply fields;
  the `env` op; [Restarts](#restarts-11). Before any release, `create`'s defaults changed: `argv` was the
  daemon's `$SHELL` as a non-login shell, `cwd` the daemon's working directory, `scrollback_bytes`
  2 MiB, the socket directory `$XDG_RUNTIME_DIR/g3d` else `$TMPDIR/g3d-<uid>`, and the
  environment the daemon's own whole plus termd's variables (without `TERM_PROGRAM`), with only
  `TMUX`/`TMUX_PANE` removed and no reserved names; a status terminal had no `unseen`, and a
  failed namespace closed before reading `HELLO`; and `env_base` was a string, `"session"` (the
  default) or `"none"`. No released client depends on those.
- **1.0**: the branch-only first cut: the core above, without what is marked (1.1).
