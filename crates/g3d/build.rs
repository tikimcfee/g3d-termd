//! Embeds VCS build revision and clean/dirty state into `g3d` (and `g3d-termd`,
//! which depends on `g3d`). Never fails the build when git is absent or the
//! crate is built from a source tarball outside a checkout.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_bytes(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // `--no-optional-locks` keeps git queries from rewriting the index.
    let out = Command::new("git").arg("-C").arg(dir).arg("--no-optional-locks").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    git_bytes(dir, args).map(|b| String::from_utf8_lossy(&b).trim().to_string()).filter(|s| !s.is_empty())
}

/// Extracts the top-level path component (a root file or a top-level directory
/// such as `crates/` or `docs/`) from a repo-relative git path.
fn top_level_component(rel: &str) -> Option<&str> {
    let trimmed = rel.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.split('/').next().unwrap_or(trimmed))
}

/// Returns existing git metadata paths and working-tree watch roots so Cargo
/// reruns `build.rs` on commits, checkouts, staged changes, and unstaged edits
/// to tracked files (or files added/removed inside tracked directories) without
/// walking gitignored build outputs (`target/`, `bin/`, `vendor/`) or
/// rebuilding when nothing changed.
fn watch_paths(dir: &Path, toplevel: Option<&Path>, status_z: &[u8]) -> BTreeSet<PathBuf> {
    let abs = |p: String| {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { dir.join(p) }
    };
    let Some(git_dir) = git(dir, &["rev-parse", "--git-dir"]).map(abs) else {
        return BTreeSet::new();
    };
    let common = git(dir, &["rev-parse", "--git-common-dir"]).map(abs).unwrap_or_else(|| git_dir.clone());
    let mut watch = BTreeSet::new();
    watch.insert(git_dir.join("HEAD"));
    watch.insert(git_dir.join("index"));
    if let Some(head_ref) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        let loose = common.join(head_ref);
        if loose.exists() {
            watch.insert(loose);
        } else {
            watch.insert(common.join("packed-refs"));
            let refs_heads = common.join("refs/heads");
            let mut anc = loose.parent();
            while let Some(parent) = anc {
                if !parent.starts_with(&refs_heads) {
                    break;
                }
                if parent.exists() {
                    watch.insert(parent.to_path_buf());
                    break;
                }
                anc = parent.parent();
            }
        }
    }

    if let Some(root) = toplevel {
        // Watch every top-level tracked file and every top-level tracked
        // directory (e.g. `crates/`, `docs/`, `tools/`, `.cargo/`). Cargo
        // fingerprints watched directories recursively, so unstaged edits to
        // any tracked file and new/removed files in tracked directories re-run
        // build.rs, while gitignored `target/`, `bin/`, and `vendor/` at the
        // repo root are never walked.
        if let Some(tracked) = git_bytes(root, &["ls-files", "-z"]) {
            for entry in tracked.split(|&b| b == 0) {
                if let Ok(rel) = std::str::from_utf8(entry)
                    && let Some(top) = top_level_component(rel)
                {
                    watch.insert(root.join(top));
                }
            }
        }

        // Also watch any currently-present untracked root entries reported by
        // `status --porcelain -z` so removing them flips `local_changes` back
        // to false.
        let mut fields = status_z.split(|&b| b == 0);
        while let Some(entry) = fields.next() {
            if entry.len() < 4 {
                continue;
            }
            let xy = &entry[..2];
            if xy.contains(&b'R') || xy.contains(&b'C') {
                // Porcelain -z emits an extra NUL-terminated original path for
                // renames and copies.
                let _ = fields.next();
            }
            if xy == b"??"
                && let Ok(rel) = std::str::from_utf8(&entry[3..])
                && let Some(top) = top_level_component(rel)
            {
                watch.insert(root.join(top));
            }
        }
    }

    watch.into_iter().filter(|p| p.exists()).collect()
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    println!("cargo:rerun-if-changed=build.rs");

    let revision = git(&manifest_dir, &["rev-parse", "HEAD"]).unwrap_or_default();
    let mut local_changes = String::new();
    if !revision.is_empty() {
        let toplevel = git(&manifest_dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let status_dir = toplevel.as_deref().unwrap_or(&manifest_dir);
        let status_z = git_bytes(status_dir, &["status", "--porcelain", "-z"]).unwrap_or_default();
        local_changes = (!status_z.is_empty()).to_string();
        for p in watch_paths(&manifest_dir, toplevel.as_deref(), &status_z) {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let display_version = if revision.is_empty() {
        pkg_version
    } else {
        let short: String = revision.chars().take(7).collect();
        if local_changes == "true" { format!("{pkg_version} {short}-dirty") } else { format!("{pkg_version} {short}") }
    };

    println!("cargo:rustc-env=G3D_BUILD_REVISION={revision}");
    println!("cargo:rustc-env=G3D_BUILD_LOCAL_CHANGES={local_changes}");
    println!("cargo:rustc-env=G3D_BUILD_DISPLAY_VERSION={display_version}");
}
