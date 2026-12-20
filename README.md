# termd

A terminal multiplexer daemon. `g3d-termd` owns each terminal's pseudo-terminal (PTY), its
process tree and a [libghostty-vt](https://ghostty.org) emulator holding the terminal's screen
and exact scrollback. It outlives the clients that drive it: they connect over a Unix socket to
create terminals, type into them, watch them and take them over, and reconnect to find every
terminal as it was.

It runs as two processes: the **holder** (the shells' parent, keeper of their PTY descriptors and
saved screens) and the **brain** (the emulators and the socket server). The brain can crash or be
upgraded in place without ending a shell; `g3d upgrade --holder` re-executes the holder itself the
same way.

Linux and macOS. One daemon per *namespace*; its socket is `termd-<ns>.sock` in
`/run/user/<uid>/g3d/` when that runtime directory is the user's, else `/tmp/g3d-<uid>/`, or in
`$G3D_TERMD_DIR` when that is set.

## Build and install

Needs Rust 1.96 or newer, `curl`, and `sha256sum` or `shasum`. Nothing else: the first build
fetches libghostty-vt's release tarballs and a pinned Zig into a per-user cache, checks each
against a pinned SHA-256 and its minisign signature (`crates/g3d-vendor`), and unpacks them into
`vendor/` (`tools/vendor.sh`). Later builds and new checkouts fill from the cache.

```
make                            # build g3d-termd + g3d, install into $G3D_BIN_DIR ($HOME/.local/bin)
G3D_BIN_DIR=$PWD/bin make       # install somewhere else (a checkout that must not replace yours)
make check                      # fmt, clippy (with and without test hooks), cargo test
```

Installing copies each binary beside the old one and renames it over, so a running daemon keeps
its inode and `g3d upgrade` hands every terminal to the new build without ending a shell.

**Upgrading across 1.14: clients first.** From protocol 1.14 the daemon sends a `mode: "cells"`
subscriber a frame only when the subscriber has granted one (`CREDIT`), so it refuses a cells
subscribe from a client that announces an older protocol (`unsupported`): that client would be
sent its first screen and nothing after it. A client written for 1.14 can subscribe `raw` to an
older daemon (glyph3d-rs's `term-session` does, by default), so the order that never leaves a
viewer without its terminals is: update and restart every
program that subscribes `cells` to the namespace, on every host that connects to it, then
install the daemon and run `g3d upgrade`. Clients that subscribe `raw` (`g3d attach`, `watch`)
are not affected ([PROTOCOL.md](docs/PROTOCOL.md), `CREDIT`).

## `g3d`: the client

```
g3d ls                              # the namespace's terminals
g3d new work -- bash                # create one (starts the daemon if none is running)
g3d attach work                     # attach from any real terminal; Ctrl-\ twice detaches
g3d attach work --take              # ... and make its size follow this window
g3d watch work                      # read-only
g3d capture work --history 500      # the screen and scrollback as text (--vt: with styles)
g3d send work 'make test'           # type bytes as given; then: g3d key work enter
g3d paste work < notes.txt          # paste (bracketed when the program asked for it)
g3d rename work builder             # label it: shown beside its id everywhere (inside one: g3d rename builder)
g3d status --follow                 # the daemon's status document, as it changes
g3d upgrade                         # hand every terminal to the installed g3d-termd
g3d kill work                       # end a terminal and its process tree
g3d stop                            # end the namespace: every shell in it
```

`--ns NAME` picks a namespace (default `default`); `--socket PATH` names a socket directly.

## The protocol

[docs/PROTOCOL.md](docs/PROTOCOL.md) is the whole public contract: length-prefixed frames over a
Unix socket, JSON requests and events, raw PTY bytes, repaints, keys, pastes and mouse in the
program's live modes, the status stream, and the restart rules. `g3d-wire` is its Rust codec and
types; nothing in it needs Rust, and the page has a short Python client.

## Docs

- [docs/PROTOCOL.md](docs/PROTOCOL.md) — the wire protocol (public, versioned)
- [docs/DESIGN.md](docs/DESIGN.md) — the design: holder and brain, the environment a terminal
  gets, process trees, defaults, status, building and vendoring
- [docs/MACOS.md](docs/MACOS.md) — what macOS does differently and how termd meets it
- [docs/CHECKS.md](docs/CHECKS.md) — the checks, and what the test suites cover

## Layout

```
crates/
  g3d-wire/     the protocol: frame codec, op/event types, the query filter (no I/O)
  g3d-hold/     the holder: PTY fds, spawning, reaping, the screen store, brain supervision
  g3d-termd/    the daemon binary: the holder's entry and the brain
  g3d/          the client binary and library
  g3d-vendor/   the minisign check tools/vendor.sh runs on each download
tools/vendor.sh fills vendor/ with libghostty-vt + Zig, verified
```

MIT licensed.
