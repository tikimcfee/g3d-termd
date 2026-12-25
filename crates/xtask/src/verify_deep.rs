//! Deep seeded fuzz verification for `g3d-vt` (`xtask verify-deep --seeds <N>`).
//!
//! Invokes `cargo test --release -p g3d-vt --test frozen_goldens -- --nocapture` with
//! `G3D_VT_FUZZ_SEEDS=<N>`, scaling the randomized live-vs-restored snapshot fuzz,
//! `format_rows` VT repaint roundtrip fuzz, and `resize_tracking_rows` anchor fuzz.

use crate::check::cargo_bin;
use std::path::Path;
use std::process::Command;

pub const FUZZ_SEEDS_ENV: &str = "G3D_VT_FUZZ_SEEDS";

fn validate_seeds(seeds: u64) -> Result<String, String> {
    if seeds == 0 {
        return Err("--seeds must be >= 1".to_owned());
    }
    Ok(seeds.to_string())
}

fn verify_deep_args() -> &'static [&'static str] {
    &["test", "--release", "-p", "g3d-vt", "--test", "frozen_goldens", "--", "--nocapture"]
}

/// Runs `g3d-vt`'s `frozen_goldens` suite in release mode with `G3D_VT_FUZZ_SEEDS=seeds`.
pub fn run(root: &Path, seeds: u64) -> Result<(), String> {
    let seed_str = validate_seeds(seeds)?;
    let args = verify_deep_args();
    println!("==> xtask verify-deep: {FUZZ_SEEDS_ENV}={seed_str} cargo {}", args.join(" "));
    let status = Command::new(cargo_bin())
        .current_dir(root)
        .env(FUZZ_SEEDS_ENV, &seed_str)
        .args(args)
        .status()
        .map_err(|e| format!("failed to start `cargo {}`: {e}", args.join(" ")))?;
    if !status.success() {
        return Err(format!("verify-deep failed ({status}) with {FUZZ_SEEDS_ENV}={seed_str}"));
    }
    println!("xtask verify-deep: passed with {seed_str} seeds");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_seeds_is_refused() {
        let err = validate_seeds(0).unwrap_err();
        assert!(err.contains("--seeds"), "{err}");
        assert_eq!(validate_seeds(250).unwrap(), "250");
    }

    #[test]
    fn command_targets_release_frozen_goldens() {
        let args = verify_deep_args();
        assert!(args.contains(&"--release"));
        assert!(args.contains(&"g3d-vt"));
        assert!(args.contains(&"frozen_goldens"));
        assert!(args.contains(&"--nocapture"));
    }
}
