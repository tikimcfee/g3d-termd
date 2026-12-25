# termd — the terminal daemon (g3d-termd) and its client (g3d).
#
#   make            Build g3d-termd and g3d (release) and install them into $(G3D_BIN_DIR)
#   make arm64      Build static Linux arm64 g3d-termd and g3d into bin/linux-arm64 (cargo-zigbuild)
#   make check      xtask check: fmt, clippy (with and without test hooks), doc-refs, cargo test
#   make notices    make, then write the third-party notices beside the binaries (needs cargo-about)
#   make audit      hold the locked dependency graph to deny.toml (needs cargo-deny and the network)
#   make clean      cargo clean (not the installed binaries)
#
# G3D_BIN_DIR is the ONE place the binaries live (default $(HOME)/.local/bin). A checkout that must
# not replace the installed build sets its own: G3D_BIN_DIR=$PWD/bin make.
#
# crates/xtask does the work of the targets and workspace automation:
#   check.rs        single-source check gate (fmt, clippy x2, doc-refs, test, optional --clean)
#   doc_refs.rs     verifies backticked repo paths, PROTOCOL.md ENGINE/PROTO parity, NOTICE texts
#   bench.rs        release VT/cells benchmark runner with JSON save & compare
#   verify_deep.rs  release-mode seeded fuzz runner for g3d-vt
#   release.rs      builds without the test hooks, remaps every path into this machine out of the
#                   binaries, and installs neither when one still names it
#   notices.rs      writes what a release that bundles the binaries carries. A plain `make` removes
#                   that file, since it describes the build it was written after
# Linux and macOS only (no PTYs elsewhere; docs/DESIGN.md).
#
# CARGO_ABOUT and CARGO_DENY name the two tools when they are not on PATH (cargo install --locked
# cargo-about --features cli; cargo install --locked cargo-deny).

G3D_BIN_DIR ?= $(HOME)/.local/bin
BIN_DIR     := $(abspath $(G3D_BIN_DIR))
ARM64_DIR   ?= $(CURDIR)/bin/linux-arm64
CARGO_ABOUT ?= cargo-about
CARGO_DENY  ?= cargo-deny
XTASK       := cargo run -q --release --locked -p xtask --
XTASK_DEV   := cargo run -q --locked -p xtask --

.PHONY: install arm64 check notices audit clean

install:
	$(XTASK) install --bindir "$(BIN_DIR)"

arm64:
	$(XTASK) arm64 --out "$(ARM64_DIR)"

check:
	$(XTASK_DEV) check

notices: install
	$(XTASK) notices --bindir "$(BIN_DIR)" --cargo-about "$(CARGO_ABOUT)"

audit:
	$(CARGO_DENY) check advisories licenses sources

clean:
	cargo clean
