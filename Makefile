# termd — the terminal daemon (g3d-termd) and its client (g3d).
#
#   make            Build g3d-termd and g3d (release) and install them into $(G3D_BIN_DIR)
#   make check      cargo fmt --check, clippy (with and without the test hooks), cargo test
#   make clean      cargo clean (not vendor/, not the installed binaries)
#
# G3D_BIN_DIR is the ONE place the binaries live (default $(HOME)/.local/bin). A checkout that must
# not replace the installed build sets its own: G3D_BIN_DIR=$PWD/bin make.
#
# libghostty-vt builds from vendor/ (gitignored), which tools/vendor.sh fills before every build:
# the first fetches and verifies libghostty-vt's release tarballs and Zig into the per-user cache,
# the rest return at once. Release builds have no test hooks (the `test-hooks` feature is the
# tests' alone). Linux and macOS only (no PTYs elsewhere; docs/DESIGN.md).

G3D_BIN_DIR ?= $(HOME)/.local/bin
BIN_DIR     := $(abspath $(G3D_BIN_DIR))
CARGO_OUT   := $(or $(CARGO_TARGET_DIR),target)
HOST_OS     := $(shell uname -s)

.PHONY: install vendor check clean

install: vendor
ifneq ($(filter Linux Darwin,$(HOST_OS)),)
	CARGO_BUILD_JOBS=$${CARGO_BUILD_JOBS:-8} cargo build --release --locked -p g3d-termd -p g3d
	# Copy, then rename over: a running daemon holds g3d-termd ("text file busy" for a cp onto it),
	# and a rename leaves its inode running while the next start (or `g3d upgrade`) gets the new.
	@mkdir -p $(BIN_DIR)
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

clean:
	cargo clean
