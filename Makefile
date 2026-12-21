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
# libghostty-vt builds from vendor/ (gitignored), which tools/vendor.sh fills before every build:
# the first fetches and verifies libghostty-vt's release tarballs and Zig into the per-user cache,
# the rest return at once. Release builds have no test hooks (the `test-hooks` feature is the
# tests' alone). Linux and macOS only (no PTYs elsewhere; docs/DESIGN.md).
#
# The binaries name no path into the machine that built them: they are bundled into releases that
# leave it. The panic locations of registry dependencies are absolute paths under the home
# directory (141 strings in one g3d-termd, measured 2026-12-21), so the build remaps the home,
# cargo's home and this checkout with --remap-path-prefix (and the toolchain's sources, below,
# which name no person). The flags go in as a --config: cargo
# joins `target.*.rustflags` with a host's own (a `build.rustflags` beside one is dropped whole),
# while RUSTFLAGS in the environment would replace them, so it is unset for this build. Then both
# binaries are read back, and `make` stops before installing one that still names the home
# directory, cargo's home or the checkout.
#
# A release that bundles the binaries also carries their third-party notices: `make notices`
# writes $(NOTICES) beside them (crates/g3d-vendor says from what), and a plain `make` removes
# that file, since it describes the build it was written after. CARGO_ABOUT and CARGO_DENY name
# the two tools when they are not on PATH (cargo install --locked cargo-about --features cli;
# cargo install --locked cargo-deny).

G3D_BIN_DIR ?= $(HOME)/.local/bin
BIN_DIR     := $(abspath $(G3D_BIN_DIR))
CARGO_OUT   := $(or $(CARGO_TARGET_DIR),target)
HOST_OS     := $(shell uname -s)
CARGO_HOME_DIR := $(or $(CARGO_HOME),$(HOME)/.cargo)
# The toolchain's own sources, under the name its prebuilt standard library already gives them
# (/rustc/<commit hash>; the release, for a toolchain built without a hash). No private path, but
# a panic in standard-library code instantiated here otherwise reads as wherever this host
# unpacked rust-src. Empty without rust-src: nothing to remap then.
RUST_SRC    := $(wildcard $(shell rustc --print sysroot 2>/dev/null)/lib/rustlib/src/rust)
RUST_ID     := $(shell rustc -vV 2>/dev/null | sed -n -e 's/^commit-hash: //p' -e 's/^release: //p' | grep -v '^unknown$$' | head -1)
comma       := ,
NOTICES     := $(BIN_DIR)/g3d-termd-THIRD-PARTY-NOTICES.txt
CARGO_ABOUT ?= cargo-about
CARGO_DENY  ?= cargo-deny
# rustc applies the last prefix that matches, so the widest path comes first.
REMAP_FLAGS := "--remap-path-prefix=$(HOME)=~", "--remap-path-prefix=$(CARGO_HOME_DIR)=~/.cargo", $(if $(and $(RUST_SRC),$(RUST_ID)),"--remap-path-prefix=$(RUST_SRC)=/rustc/$(RUST_ID)"$(comma) )"--remap-path-prefix=$(CURDIR)=."

.PHONY: install vendor check notices audit clean

install: vendor
ifneq ($(filter Linux Darwin,$(HOST_OS)),)
ifeq ($(filter-out /,$(HOME)),)
	@echo "g3d-termd: HOME is unset or /, so there is no home directory to keep out of the binaries" >&2; exit 1
endif
	env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_JOBS=$${CARGO_BUILD_JOBS:-8} \
	    cargo build --release --locked -p g3d-termd -p g3d \
	    --config 'target."cfg(all())".rustflags=[$(REMAP_FLAGS)]'
	@for bin in g3d-termd g3d; do \
	    [ -r $(CARGO_OUT)/release/$$bin ] || { echo "g3d-termd: cannot read $(CARGO_OUT)/release/$$bin to check it" >&2; exit 1; }; \
	    if LC_ALL=C grep -a -q -F -e '$(HOME)' -e '$(CARGO_HOME_DIR)' -e '$(CURDIR)' $(CARGO_OUT)/release/$$bin; then \
	        echo "g3d-termd: $(CARGO_OUT)/release/$$bin names $(HOME), $(CARGO_HOME_DIR) or $(CURDIR): not installed" >&2; exit 1; \
	    fi; \
	done
	# Copy, then rename over: a running daemon holds g3d-termd ("text file busy" for a cp onto it),
	# and a rename leaves its inode running while the next start (or `g3d upgrade`) gets the new.
	@mkdir -p $(BIN_DIR)
	@rm -f $(NOTICES)
	cp $(CARGO_OUT)/release/g3d-termd $(BIN_DIR)/g3d-termd.new && mv -f $(BIN_DIR)/g3d-termd.new $(BIN_DIR)/g3d-termd
	cp $(CARGO_OUT)/release/g3d $(BIN_DIR)/g3d.new && mv -f $(BIN_DIR)/g3d.new $(BIN_DIR)/g3d
	@echo "Installed $(BIN_DIR)/g3d-termd $(BIN_DIR)/g3d"
else
	@echo "g3d-termd: not built on $(HOST_OS) (no PTYs; see docs/DESIGN.md)" >&2; exit 1
endif

vendor:
	@tools/vendor.sh

check: vendor
	cargo fmt --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy --workspace --all-targets --features g3d-termd/test-hooks -- -D warnings
	cargo test --workspace --features g3d-termd/test-hooks

notices: install
	cargo run -q --release --locked -p g3d-vendor -- notices $(CARGO_ABOUT) $(NOTICES)

audit:
	$(CARGO_DENY) check advisories licenses sources

clean:
	cargo clean
