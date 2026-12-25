//! Workspace check runner (`xtask check`): single source of truth shared by `make check` and
//! automated CI / check scripts.
//!
//! Runs in order:
//! 1. `cargo fmt --check`
//! 2. `cargo clippy --workspace --all-targets -- -D warnings`
//! 3. `cargo clippy --workspace --all-targets --features g3d-termd/test-hooks -- -D warnings`
//! 4. `xtask doc-refs` (inline, catching dead doc paths, PROTOCOL.md drift, and NOTICE drift)
//! 5. `cargo test --workspace --features g3d-termd/test-hooks`
//!
//! With `--clean`, also verifies `git status --porcelain` is empty before and after the run.

use crate::doc_refs;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

const DEFAULT_TEST_THREADS: &str = "4";

/// Resolves the `cargo` binary to invoke (honouring `CARGO` when run via `cargo run`).
pub(crate) fn cargo_bin() -> OsString {
    std::env::var_os("CARGO").filter(|v| !v.is_empty()).unwrap_or_else(|| OsString::from("cargo"))
}

/// Returns `env_val` when set and non-empty, otherwise `"4"`.
fn effective_test_threads(env_val: Option<&OsStr>) -> OsString {
    env_val.filter(|v| !v.is_empty()).map(OsStr::to_os_string).unwrap_or_else(|| OsString::from(DEFAULT_TEST_THREADS))
}

/// Fails loud if `git status --porcelain` under `root` reports any modified or untracked files.
pub fn check_clean_tree(root: &Path) -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|e| format!("cannot run git status --porcelain: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!("git status --porcelain failed ({}): {stderr}", out.status));
    }
    let dirty = String::from_utf8_lossy(&out.stdout);
    let dirty_lines: Vec<&str> = dirty.lines().filter(|l| !l.trim().is_empty()).collect();
    if !dirty_lines.is_empty() {
        return Err(format!(
            "working tree is not clean ({} dirty path(s)):\n{}",
            dirty_lines.len(),
            dirty_lines.join("\n")
        ));
    }
    Ok(())
}

fn run_cargo_step(root: &Path, step: &str, args: &[&str], extra_env: &[(&str, &OsStr)]) -> Result<(), String> {
    println!("==> xtask check {step}: cargo {}", args.join(" "));
    let mut cmd = Command::new(cargo_bin());
    cmd.current_dir(root).args(args);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let status = cmd.status().map_err(|e| format!("failed to start `cargo {}`: {e}", args.join(" ")))?;
    if !status.success() {
        return Err(format!("`cargo {}` failed ({status})", args.join(" ")));
    }
    Ok(())
}

/// Runs the full workspace check suite in `root`.
pub fn run(root: &Path, clean: bool) -> Result<(), String> {
    if clean {
        println!("==> xtask check [clean-pre]: git status --porcelain");
        check_clean_tree(root)?;
    }

    run_cargo_step(root, "[1/5]", &["fmt", "--check"], &[])?;
    run_cargo_step(root, "[2/5]", &["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"], &[])?;
    run_cargo_step(
        root,
        "[3/5]",
        &["clippy", "--workspace", "--all-targets", "--features", "g3d-termd/test-hooks", "--", "-D", "warnings"],
        &[],
    )?;

    println!("==> xtask check [4/5]: xtask doc-refs");
    doc_refs::run(root)?;

    let test_threads = effective_test_threads(std::env::var_os("RUST_TEST_THREADS").as_deref());
    run_cargo_step(
        root,
        "[5/5]",
        &["test", "--workspace", "--features", "g3d-termd/test-hooks"],
        &[("RUST_TEST_THREADS", test_threads.as_os_str())],
    )?;

    if clean {
        println!("==> xtask check [clean-post]: git status --porcelain");
        check_clean_tree(root)?;
    }

    println!("xtask check: all 5 checks passed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempGitRepo(PathBuf);

    impl TempGitRepo {
        fn new() -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("xtask-check-git-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let status = Command::new("git").current_dir(&dir).args(["init", "-q"]).status().unwrap();
            assert!(status.success(), "git init failed");
            Self(dir)
        }
    }

    impl Drop for TempGitRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_threads_defaults_to_four_and_honours_override() {
        assert_eq!(effective_test_threads(None), OsString::from("4"));
        assert_eq!(effective_test_threads(Some(OsStr::new(""))), OsString::from("4"));
        assert_eq!(effective_test_threads(Some(OsStr::new("8"))), OsString::from("8"));
    }

    #[test]
    fn clean_tree_check_passes_when_empty_and_lists_dirty_paths_when_not() {
        let repo = TempGitRepo::new();
        check_clean_tree(&repo.0).expect("fresh empty git repo is clean");

        fs::write(repo.0.join("stray.txt"), "dirty\n").unwrap();
        let err = check_clean_tree(&repo.0).unwrap_err();
        assert!(err.contains("not clean"), "{err}");
        assert!(err.contains("stray.txt"), "{err}");
    }
}
