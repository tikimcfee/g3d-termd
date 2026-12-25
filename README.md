# termd

A terminal multiplexer daemon. `g3d-termd` owns each terminal's pseudo-terminal (PTY), its
process tree and a pure-Rust `g3d-vt` emulator holding the terminal's screen and exact scrollback.
It outlives the clients that drive it: they connect over a Unix socket to create terminals, type
into them, watch them and take them over, and reconnect to find every terminal as it was.

It runs as two processes: the **holder** (the shells' parent, keeper of their PTY descriptors and
saved screens) and the **brain** (the emulators and the socket server). The brain can crash or be
upgraded in place without ending a shell; `g3d upgrade --holder` re-executes the holder itself the
same way.

Linux and macOS. One daemon per *namespace*; its socket is `termd-<ns>.sock` in
`/run/user/<uid>/g3d/` when that runtime directory is the user's, else `/tmp/g3d-<uid>/`, or in
`$G3D_TERMD_DIR` when that is set.

## Build and install

Needs Rust 1.96 or newer and `make` — 100% pure Rust, zero C or Zig toolchain.

```
make                            # build g3d-termd + g3d, install into $G3D_BIN_DIR ($HOME/.local/bin)
G3D_BIN_DIR=$PWD/bin make       # install somewhere else (a checkout that must not replace yours)
make check                      # xtask check: fmt, clippy (with and without test hooks), doc-refs, cargo test
```

Installing copies each binary beside the old one and renames it over, so a running daemon keeps
its inode and `g3d upgrade` hands every terminal to the new build without ending a shell.

**Upgrading across 1.14–1.16.** From protocol 1.14 the daemon gates `mode: "cells"` delivery on
`FRAME_ACK` frames (`0x04`, extended in 1.15 to a `W = 3` IO sliding window + leading-edge
`pace_hz` token bucket), so it refuses a cells subscribe from a client announcing below `[1, 14]`
(`unsupported`). Across 1.14 → 1.15 → 1.16, daemons and clients upgrade with zero downtime because
the `0x04` wire framing and `[1, 14]` minimum handshake check are unchanged; from pre-1.14, upgrade
cells clients first. Clients that subscribe `raw` (`g3d attach`, `watch`) are not affected
([PROTOCOL.md](docs/PROTOCOL.md), `FRAME_ACK`, `set_pace`).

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
g3d upgrade                         # hand every terminal to the installed g3d-termd (`--all`: every running daemon)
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
  glyph-unicode/  zero-dependency UCD 15.1.0 display-width & UAX #29 grapheme tables
  g3d-vt/         pure-Rust, zero-I/O VT emulator core (`#![forbid(unsafe_code)]`)
  g3d-wire/       the protocol: frame codec, op/event types, the query filter (no I/O)
  g3d-hold/       the holder: PTY fds, spawning, reaping, the screen store, brain supervision
  g3d-termd/      the daemon binary: the holder's entry and the brain
  g3d/            the client binary and library
  xtask/          workspace automation (`make` targets & tooling): check, doc-refs, bench, verify-deep, release, notices
```

## Licence

Copyright (C) 2024-2026 tikimcfee.

This program is free software: you can redistribute it and modify it under the terms of the GNU
Affero General Public License as published by the Free Software Foundation, either version 3 of
the License, or (at your option) any later version. It comes with no warranty. `LICENSE` is the
full text. Everything up to and including commit `fb687f5` was published under the MIT licence, and
stays so.

In plain words (a summary; the licence text is what binds): make what you want from it, and what
you make from it stays open. Pass a build on, or run a changed version for other people over a
network, and they are owed your source under these same terms. No closed binaries.

Code from other projects keeps its own licence: `make notices` writes the list, with each licence
text, for the crates and the native code linked into `g3d-termd` and `g3d`.
