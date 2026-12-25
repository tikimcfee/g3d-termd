//! `xtask`: what this repository's `make` targets run, past calling cargo.
//!
//! `make` builds and installs binaries that name no machine path ([`release`]), and writes the
//! notices that travel with them ([`notices`]).

mod notices;
mod release;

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
