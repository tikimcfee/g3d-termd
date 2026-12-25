//! The third-party notices that travel with g3d-termd and g3d when they leave this machine
//! (`make notices`). Two sources, neither kept by hand: cargo-about lists the crates of the locked
//! graph for this host with the text of the licence each is used under (about.toml, about.hbs),
//! and the embedded pure-Rust provenance notices (`crates/g3d-vt/NOTICE`,
//! `crates/glyph-unicode/NOTICE`, `notices/ghostty/LICENSE`, `notices/uucode/*`) document the
//! MIT and Unicode-3.0 algorithms and tables ported directly into the workspace.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The notices' name beside the binaries. glyph3d-rs's bundles look for it under this name.
pub const NOTICES_FILE: &str = "g3d-termd-THIRD-PARTY-NOTICES.txt";

/// How about.hbs starts the line of each crate, which is how they are counted.
const CRATE_LINE: &str = "  - ";
const RULE: &str = "================================================================================";
const THIN_RULE: &str = "--------------------------------------------------------------------------------";

/// Embedded pure-Rust third-party notice entries bundled into every release:
/// `(heading, relative paths from repo root)`.
pub(crate) const EMBEDDED_NOTICES: &[(&str, &[&str])] = &[
    (
        "g3d-vt (Ghostty & Makepad MIT-licensed VT algorithms; Hoehrmann UTF-8 DFA)",
        &["crates/g3d-vt/NOTICE", "notices/ghostty/LICENSE", "notices/uucode/LICENSE_Bjoern_Hoehrmann"],
    ),
    (
        "glyph-unicode (Unicode 15.1.0 Character Database tables: Unicode-3.0)",
        &["crates/glyph-unicode/NOTICE", "notices/uucode/LICENSE_unicode"],
    ),
];

fn notice_entry(heading: &str, files: &[PathBuf]) -> Result<String, String> {
    let mut out = format!("{heading}\n{THIN_RULE}\n");
    for file in files {
        let bytes = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let trimmed = text.trim_end();
        if trimmed.is_empty() {
            return Err(format!("{}: notice file is empty", file.display()));
        }
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        out.push_str(&format!("[{name}]\n{trimmed}\n\n"));
    }
    Ok(out)
}

/// Collects the embedded pure-Rust third-party notices (MIT / Unicode-3.0) from the repository.
fn embedded_notices(root: &Path) -> Result<(String, usize), String> {
    let mut out = format!("{RULE}\nEmbedded third-party notices (g3d-vt, glyph-unicode, input encoders)\n{RULE}\n\n");
    for &(heading, rel_paths) in EMBEDDED_NOTICES {
        let paths: Vec<PathBuf> = rel_paths.iter().map(|rel| root.join(rel)).collect();
        out.push_str(&notice_entry(heading, &paths)?);
    }
    Ok((out, EMBEDDED_NOTICES.len()))
}

/// How many crates a notices text lists (a crate under two licences is listed under each).
fn crates_listed(notices: &str) -> usize {
    let lines: std::collections::BTreeSet<&str> = notices.lines().filter(|line| line.starts_with(CRATE_LINE)).collect();
    lines.len()
}

/// The crates' part: runs cargo-about into `file` and returns its text and how many crates it
/// lists.
fn crates_notices(root: &Path, about: &str, host: &str, file: &Path) -> Result<(String, usize), String> {
    let status = Command::new(about)
        .current_dir(root)
        .args(["generate", "about.hbs", "--config", "about.toml", "--workspace"])
        .args(["--target", host, "--frozen", "--fail", "--output-file"])
        .arg(file)
        .status()
        .map_err(|e| format!("could not run {about} (cargo install --locked cargo-about --features cli): {e}"))?;
    if !status.success() {
        return Err(format!(
            "{about} could not write the notices for {host}: a crate above has a licence about.toml does not accept \
             or that it could not find, or the registry sources are not fetched (build once first)"
        ));
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    match crates_listed(&text) {
        0 => Err(format!("{about} listed no crate")),
        crates => Ok((text, crates)),
    }
}

/// Writes the notices of `root`'s g3d-termd and g3d to `out`, and says how many crates and
/// embedded notice sections they list.
pub fn write(root: &Path, about: &str, out: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    // cargo-about runs in `root`, wherever this does.
    let out = &std::path::absolute(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let rustc = Command::new("rustc").arg("-vV").output().map_err(|e| format!("rustc -vV: {e}"))?;
    let rustc = String::from_utf8_lossy(&rustc.stdout).into_owned();
    let host = rustc
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or("rustc -vV names no host to list dependencies for")?;
    let (embedded, sections) = embedded_notices(root)?;

    // cargo-about writes beside `out`, and the whole text is written under a second name and
    // renamed over `out`: a failure leaves no half of a notices file, and neither of the two.
    let crates_file = PathBuf::from(format!("{}.crates", out.display()));
    let crates = crates_notices(root, about, host, &crates_file);
    let _ = std::fs::remove_file(&crates_file);
    let (crates_text, crates) = crates?;
    let whole = PathBuf::from(format!("{}.new", out.display()));
    // A document for whoever receives the binaries: readable whatever umask wrote it.
    std::fs::write(&whole, format!("{}\n\n{embedded}", crates_text.trim_end()))
        .and_then(|()| std::fs::set_permissions(&whole, std::fs::Permissions::from_mode(0o644)))
        .and_then(|()| std::fs::rename(&whole, out))
        .map_err(|e| {
            let _ = std::fs::remove_file(&whole);
            format!("{}: {e}", out.display())
        })?;
    println!("notices: {crates} crates and {sections} embedded notice sections listed in {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CRATE_LINE, crates_listed, embedded_notices};
    use std::path::Path;

    #[test]
    fn embedded_notices_include_g3d_vt_ghostty_hoehrmann_and_unicode_texts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let (text, sections) = embedded_notices(&root).unwrap();
        assert_eq!(sections, 2);
        for expected in ["Ghostty", "Mitchell Hashimoto", "Bjoern Hoehrmann", "Unicode-3.0", "UNICODE LICENSE V3"] {
            assert!(text.contains(expected), "missing {expected:?} in embedded notices");
        }
    }

    #[test]
    fn missing_embedded_notice_file_is_an_error() {
        let empty = std::env::temp_dir().join(format!("xtask-empty-notices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        let err = embedded_notices(&empty).unwrap_err();
        assert!(err.contains("crates/g3d-vt/NOTICE"), "{err}");
        std::fs::remove_dir_all(&empty).unwrap();
    }

    /// The count reads the lines about.hbs writes, so the two cannot drift apart unseen.
    #[test]
    fn crates_are_counted_once_by_the_line_the_template_writes() {
        let template = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../about.hbs")).unwrap();
        let crate_lines: Vec<&str> = template.lines().filter(|line| line.contains("{{crate.name}}")).collect();
        assert_eq!(crate_lines.len(), 1, "{crate_lines:?}");
        assert!(crate_lines[0].starts_with(CRATE_LINE), "{crate_lines:?}");
        assert_eq!(crates_listed("MIT\n  - a 1.0.0\n  - b 0.2.1\nApache\n  - a 1.0.0\n - not one\n"), 2);
        assert_eq!(crates_listed("Third-party notices\n"), 0);
    }
}
