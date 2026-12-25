# AGENTS.md — termd for agents

termd is a terminal multiplexer daemon: `g3d-termd` holds PTYs, process trees and one
pure-Rust `g3d-vt` emulator per terminal; `g3d` is its client; `docs/PROTOCOL.md` is the public
wire. Native builds are 100% pure Rust (zero Zig/C toolchain) on Linux and macOS (`make arm64`
optionally uses `cargo-zigbuild` for static Linux arm64 cross-builds). Read `docs/DESIGN.md` before
changing a subsystem; it names the section each part is designed in.

## Layout

```
Cargo.toml            workspace (members crates/*): shared versions, pure-Rust dependencies
.cargo/config.toml    caps parallel build jobs
crates/
  glyph-unicode/      zero-dependency Unicode 15.1.0 display-column width and UAX #29
                      grapheme-break tables (Unicode-3.0 NOTICE)
  g3d-vt/             pure-Rust, zero-I/O VT emulator core (Ghostty-lineage parser, 8B cell
                      PageRing, engine row_id/row_gen, modes, SGR, OSC, reflow, formatter,
                      binary snapshot codec, UAX #29 clustering; MIT/Unicode-3.0 NOTICE).
                      53 frozen goldens certified against libghostty-vt 1.0.1 + baseline bench.
  g3d-wire/           the protocol: frame codec, op/event types, query filter. No I/O.
                      Its tests read PROTOCOL.md's hex examples and error table straight
                      out of the doc (include_str), so the doc and the codec can't drift.
  g3d-hold/           the holder: the shells' parent, their PTY fds, the screen store,
                      brain supervision, the holder record (tests/fixtures/holder-record-v1.bin)
  g3d-termd/          the daemon binary: holder entry + the brain (owner threads, g3d-vt,
                      the socket server, status, env, keys, paste, mouse, cells, repaint)
    tests/            integration tests, each against a private daemon (tests/common/)
  g3d/                client library (client, start, paths) + the `g3d` binary
  xtask/              workspace automation (`make` targets & dev tools): check, doc-refs, bench,
                      verify-deep, release build/install, arm64 cross-build, third-party notices.
                      Tooling here is Rust: no shell scripts
notices/              verbatim third-party licence texts (Ghostty MIT, Hoehrmann MIT, Unicode-3.0)
about.toml, about.hbs the licences `make notices` accepts, and the notices' template
deny.toml             what `make audit` holds the locked graph to (zero git dependencies)
docs/                 PROTOCOL.md (public), DESIGN.md, MACOS.md, CHECKS.md
Makefile              `make` = release build + install into G3D_BIN_DIR; `make arm64` = static
                      Linux arm64 cross-build into bin/linux-arm64; `make check`;
                      `make notices`; `make audit`
```

Known clients outside this repository: rmuxai's `agent-termd` (its terminal backend, on the
`g3d` and `g3d-wire` crates by git rev) and glyph3d-rs's `termd-client` (its own codec). A change
to the wire or to those crates' public API is a change for them too.

## How to test

From the repository root (`docs/CHECKS.md` has what each suite covers):

```
make check                         # runs `xtask check` (fmt, clippy x2, doc-refs, test)
cargo run -p xtask -- check --clean
cargo run -p xtask -- doc-refs
cargo run -p xtask -- bench --save /tmp/bench.json
cargo run -p xtask -- verify-deep --seeds 2000
```

Or run the individual cargo gates directly:

```
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features g3d-termd/test-hooks -- -D warnings
cargo test --workspace --features g3d-termd/test-hooks
```

- The daemon's tests need `--features g3d-termd/test-hooks`; without it they fail loud saying so.
  Release builds (`make`) never have the hooks.
- `make` is how a binary that leaves this machine is built: it remaps the home directory, cargo's
  home and the checkout out of every path rustc writes, and stops before installing a binary that
  still names one (`crates/xtask/src/release.rs` says why). A bare `cargo build --release` leaves them in.
- `make notices` then writes `g3d-termd-THIRD-PARTY-NOTICES.txt` beside the binaries, which is what
  a release that bundles them carries: the crates of the locked graph (cargo-about, `about.toml`)
  and the embedded pure-Rust provenance notices (`crates/g3d-vt/NOTICE`,
  `crates/glyph-unicode/NOTICE`, `notices/ghostty/LICENSE`, `notices/uucode/*`) (`crates/xtask`).
  `make audit` holds the locked graph to `deny.toml` (cargo-deny: advisories, yanked versions,
  licences, sources); it fetches the advisory database, so it is not part of `make check`.
- Keep `CARGO_BUILD_JOBS` at 8 or below on shared machines.
- To build without replacing the installed binaries: `G3D_BIN_DIR=$PWD/bin make`.

## The scratch-daemon rule

A daemon started for a test, by a test or by hand, never shares a namespace or socket with a
person's live daemons. `g3d stop` ends every shell in a namespace.

- Give it its own directory and namespace: `G3D_TERMD_DIR=/tmp/<short> g3d --ns <name> new …`
  (and the same `G3D_TERMD_DIR` and `--ns` for every `g3d` call against it). `G3D_TERMD_DIR` moves
  the socket and log there.
- Keep the socket path under 100 bytes: `g3d-termd` refuses a longer one at start (macOS caps a
  Unix socket path at 104). That is why it is `/tmp/<short>`, not a deep temporary directory.
- Stop it when done: `G3D_TERMD_DIR=/tmp/<short> g3d --ns <name> stop`.
- The cargo tests already do this (a private socket under `CARGO_TARGET_TMPDIR` per daemon).

## Conventions

- `docs/PROTOCOL.md` is the contract: if the daemon and the page disagree, the daemon has a bug.
  A wire change bumps the protocol minor there and in `g3d-wire`; the hold protocol (holder ↔
  brain) is versioned separately (`g3d_hold::HOLD`).
- No compatibility shims or aliases: rename cleanly and update every caller in the same change.
- Fail loud at seams: a fallback logs its true cause and what it degraded from.
- `rustfmt.toml`: 120 columns.
- No machine names or personal home paths in tracked files; fixtures use neutral names.
