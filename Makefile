# termd — the terminal daemon (g3d-termd) and its client (g3d).
#
#   make            Build g3d-termd and g3d (release) and install them into $(G3D_BIN_DIR)
#   make check      cargo fmt --check, clippy (with and without the test hooks), cargo test
#   make notices    make, then write the third-party notices beside the binaries (needs cargo-about)
#   make audit      hold the locked dependency graph to deny.toml (needs cargo-deny and the network)
#   make clean      cargo clean (not vendor/, not the installed binaries)
#
# G3D_BIN_DIR is the ONE place the binaries live (default $(HOME)/.local/bin). A checkout that must
# not replace the installed build sets its own: G3D_BIN_DIR=$PWD/bin make.
#
# crates/xtask does the work of the targets that are more than a cargo command:
#   vendor.rs   fills vendor/ (gitignored) before every build with libghostty-vt's release tarballs
#               and Zig, verified, from the per-user cache; it returns at once when it is full
#   release.rs  builds without the test hooks, remaps every path into this machine out of the
#               binaries, and installs neither when one still names it
#   notices.rs  writes what a release that bundles the binaries carries. A plain `make` removes
#               that file, since it describes the build it was written after
# Linux and macOS only (no PTYs elsewhere; docs/DESIGN.md).
#
# CARGO_ABOUT and CARGO_DENY name the two tools when they are not on PATH (cargo install --locked
# cargo-about --features cli; cargo install --locked cargo-deny).

G3D_BIN_DIR ?= $(HOME)/.local/bin
BIN_DIR     := $(abspath $(G3D_BIN_DIR))
CARGO_ABOUT ?= cargo-about
CARGO_DENY  ?= cargo-deny
XTASK       := cargo run -q --release --locked -p xtask --

.PHONY: install vendor check notices audit clean

install:
	$(XTASK) install --bindir "$(BIN_DIR)"

vendor:
	@$(XTASK) vendor

check: vendor
	cargo fmt --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy --workspace --all-targets --features g3d-termd/test-hooks -- -D warnings
	cargo test --workspace --features g3d-termd/test-hooks

notices: install
	$(XTASK) notices --bindir "$(BIN_DIR)" --cargo-about "$(CARGO_ABOUT)"

audit:
	$(CARGO_DENY) check advisories licenses sources

clean:
	cargo clean
