//! Embeds VCS build revision and clean/dirty state into `g3d` (and `g3d-termd`,
//! which depends on `g3d`). Never fails the build when git is absent or the
//! crate is built from a source tarball outside a checkout.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git_raw(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    git_raw(dir, args).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Returns the existing git metadata files this checkout's HEAD depends on so
/// Cargo reruns `build.rs` on commits, checkouts, and staged changes without
/// invalidating builds from unrelated worktrees.
fn watch_paths(dir: &Path) -> Vec<PathBuf> {
    let abs = |p: String| {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { dir.join(p) }
    };
    let Some(git_dir) = git(dir, &["rev-parse", "--git-dir"]).map(abs) else {
        return Vec::new();
    };
    let common = git(dir, &["rev-parse", "--git-common-dir"]).map(abs).unwrap_or_else(|| git_dir.clone());
    let mut watch = vec![git_dir.join("HEAD"), git_dir.join("index")];
    if let Some(head_ref) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        let loose = common.join(head_ref);
        if loose.exists() {
            watch.push(loose);
        } else {
            watch.push(common.join("packed-refs"));
            let refs_heads = common.join("refs/heads");
            let mut anc = loose.parent();
            while let Some(parent) = anc {
                if !parent.starts_with(&refs_heads) {
                    break;
                }
                if parent.exists() {
                    watch.push(parent.to_path_buf());
                    break;
                }
                anc = parent.parent();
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
        // `--no-optional-locks` keeps `git status` from rewriting the index.
        if let Some(status) = git_raw(&manifest_dir, &["--no-optional-locks", "status", "--porcelain"]) {
            local_changes = (!status.trim().is_empty()).to_string();
        }
        for p in watch_paths(&manifest_dir) {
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
