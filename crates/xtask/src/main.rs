//! `xtask`: workspace automation and what this repository's `make` targets run.
//!
//! - [`check`]: full workspace check gate (`fmt`, `clippy`, `doc-refs`, `test`, optional `--clean`)
//! - [`doc_refs`]: backticked doc path, `PROTOCOL.md` `ENGINE`/`PROTO`, and embedded NOTICE checks
//! - [`bench`]: release VT/cells benchmark runner with JSON save & before-vs-after comparison
//! - [`verify_deep`]: release-mode seeded fuzz suite for `g3d-vt`
//! - [`release`]: builds and installs binaries that name no machine path
//! - [`notices`]: writes the third-party notices that travel with releases

mod bench;
mod check;
mod doc_refs;
mod notices;
mod release;
mod verify_deep;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "xtask", about, max_term_width = 100)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run fmt, clippy (with and without test hooks), doc-refs, and workspace tests.
    Check {
        /// Fail if `git status --porcelain` is non-empty before or after the checks.
        #[arg(long)]
        clean: bool,
    },
    /// Verify backticked repo paths in docs, PROTOCOL.md ENGINE/PROTO parity, and NOTICE files.
    DocRefs,
    /// Run release VT/cells benchmarks and record release binary sizes; save or compare JSON.
    Bench {
        /// Atomically write the JSON benchmark report to FILE.
        #[arg(long, value_name = "FILE")]
        save: Option<PathBuf>,
        /// Compare against a previously saved JSON baseline and print a Markdown delta table.
        #[arg(long, value_name = "FILE")]
        compare: Option<PathBuf>,
        /// Maximum allowed release binary growth (%) when comparing against --compare.
        #[arg(long, value_name = "PCT", default_value_t = 15.0)]
        max_binary_growth_pct: f64,
        /// Enforce zero steady-state allocations (always enforced; accepted explicitly for scripts).
        #[arg(long)]
        fail_on_alloc: bool,
    },
    /// Run `g3d-vt` seeded fuzz suites in release mode with G3D_VT_FUZZ_SEEDS=N.
    VerifyDeep {
        /// Number of seeds per fuzz test.
        #[arg(long, value_name = "N", default_value_t = 2000)]
        seeds: u64,
    },
    /// Build g3d-termd and g3d (release), check that they name no path on this machine, and
    /// install them.
    Install {
        /// Where the binaries go.
        #[arg(long, value_name = "DIR")]
        bindir: PathBuf,
    },
    /// Build static Linux arm64 (`aarch64-unknown-linux-musl`) g3d-termd and g3d via
    /// cargo-zigbuild, check that they name no path on this machine, and stage them into DIR.
    Arm64 {
        /// Where the staged arm64 binaries go.
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
    /// Write the third-party notices beside the installed binaries.
    Notices {
        /// Where the binaries are.
        #[arg(long, value_name = "DIR")]
        bindir: PathBuf,
        /// The cargo-about program.
        #[arg(long, value_name = "PROGRAM", default_value = "cargo-about")]
        cargo_about: String,
    },
}

/// This checkout's root. Cargo names the crate it runs, so it is right from any directory.
fn root() -> Result<PathBuf, String> {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .and_then(|dir| Some(PathBuf::from(dir).parent()?.parent()?.to_path_buf()))
        .ok_or_else(|| "run it with cargo: cargo run -p xtask -- <command>".to_owned())
}

fn run(cmd: Cmd) -> Result<(), String> {
    let root = root()?;
    match cmd {
        Cmd::Check { clean } => check::run(&root, clean),
        Cmd::DocRefs => doc_refs::run(&root),
        Cmd::Bench { save, compare, max_binary_growth_pct, fail_on_alloc: _ } => {
            bench::run(&root, &bench::BenchOpts { save, compare, max_binary_growth_pct })
        }
        Cmd::VerifyDeep { seeds } => verify_deep::run(&root, seeds),
        Cmd::Install { bindir } => release::install(&root, &bindir),
        Cmd::Arm64 { out } => release::arm64(&root, &out),
        Cmd::Notices { bindir, cargo_about } => {
            notices::write(&root, &cargo_about, &bindir.join(notices::NOTICES_FILE))
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }
}
