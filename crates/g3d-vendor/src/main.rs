//! g3d-vendor: what the build needs done with vendor/, in Rust so that nothing is installed
//! for it.
//!
//!   g3d-vendor verify <public key (base64)> <file> <file.minisig>
//!   g3d-vendor notices <cargo-about program> <out file>
//!
//! `verify` checks a download against its minisign signature, for tools/vendor.sh. It exits 0
//! when the signature is good: made by that key, over the file's bytes (a prehashed signature:
//! both Ghostty and Zig sign so), with a trusted comment naming the file (`file:<name>`, so a
//! signature over another release's file doesn't pass). Anything else exits 1 saying why. The
//! script also checks each file against its pinned SHA-256.
//!
//! `notices` writes the third-party notices that travel with g3d-termd and g3d when they leave
//! this machine (`make notices`), from the checkout's root. Two sources, neither kept by hand:
//! cargo-about lists the crates of the locked graph for this host with the text of the licence
//! each is used under (about.toml, about.hbs), and libghostty-vt's own report
//! (vendor/ghostty/deps/libghostty-vt-third-party.json) says which native projects are linked
//! into the library, whose licence files are then read out of vendor/, with the texts a package
//! leaves out from notices/ (notices/README.md). A crate with a licence about.toml does not
//! accept, a linked project with fewer licence files than its licence has `AND` terms, a project
//! the report marks neither `linked` nor `build`, and a result that lists nothing are errors:
//! no notices file is written.

use minisign_verify::{PublicKey, Signature};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: g3d-vendor verify <public key> <file> <file.minisig>\n       g3d-vendor notices <cargo-about program> <out file>";

/// How about.hbs starts the line of each crate, which is how they are counted.
const CRATE_LINE: &str = "  - ";
const RULE: &str = "================================================================================";
const THIN_RULE: &str = "--------------------------------------------------------------------------------";

fn verify(key: &str, file: &Path, sig: &Path) -> Result<(), String> {
    let key = PublicKey::from_base64(key).map_err(|e| format!("public key {key}: {e}"))?;
    let text = std::fs::read_to_string(sig).map_err(|e| format!("{}: {e}", sig.display()))?;
    let sig_parsed = Signature::decode(&text).map_err(|e| format!("{}: {e}", sig.display()))?;
    let name = file.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("{}: no file name", file.display()))?;
    let names_file = sig_parsed.trusted_comment().split('\t').any(|field| field == format!("file:{name}"));
    if !names_file {
        return Err(format!(
            "{}: its trusted comment ({}) does not name {name}",
            sig.display(),
            sig_parsed.trusted_comment()
        ));
    }
    let mut stream = key.verify_stream(&sig_parsed).map_err(|e| format!("{}: {e}", sig.display()))?;
    let mut f = File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", file.display()))?;
        if n == 0 {
            break;
        }
        stream.update(&buf[..n]);
    }
    stream.finalize().map_err(|e| format!("{}: {e}", file.display()))
}

/// The licence files at the top of `dir`, by name.
fn licence_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
            path.is_file() && ["license", "licence", "notice", "copying"].iter().any(|start| name.starts_with(start))
        })
        .collect();
    files.sort();
    Ok(files)
}

/// One entry of the native section: a heading, then each licence file under its name.
fn native_entry(heading: &str, files: &[PathBuf]) -> Result<String, String> {
    let mut out = format!("{heading}\n{THIN_RULE}\n");
    for file in files {
        let bytes = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        out.push_str(&format!("[{name}]\n{}\n\n", String::from_utf8_lossy(&bytes).trim_end()));
    }
    Ok(out)
}

/// The notices of the native code linked into g3d-termd through libghostty-vt: Ghostty itself,
/// every project its third-party report marks `linked`, and the Zig runtime it is built with.
/// `supplements/<project>/` holds the licence texts a project's package leaves out. Returns the
/// text and how many of the report's projects it lists.
fn native_notices(vendor: &Path, supplements: &Path) -> Result<(String, usize), String> {
    let ghostty = vendor.join("ghostty");
    let report_path = ghostty.join("deps/libghostty-vt-third-party.json");
    let report = std::fs::read_to_string(&report_path).map_err(|e| format!("{}: {e}", report_path.display()))?;
    let report: serde_json::Value =
        serde_json::from_str(&report).map_err(|e| format!("{}: {e}", report_path.display()))?;
    let projects =
        report["third_party"].as_array().ok_or_else(|| format!("{}: no third_party list", report_path.display()))?;

    let mut out = format!("{RULE}\nNative code linked into g3d-termd through libghostty-vt\n{RULE}\n\n");
    out.push_str(&native_entry("Ghostty (libghostty-vt)", &[ghostty.join("LICENSE")])?);
    let mut linked = 0;
    for project in projects {
        let name =
            project["name"].as_str().ok_or_else(|| format!("{}: a project with no name", report_path.display()))?;
        match project["use"].as_str() {
            Some("linked") => {}
            Some("build") => continue,
            other => {
                return Err(format!("{}: {name} has use {other:?}, neither linked nor build", report_path.display()));
            }
        }
        // A fetched package is unpacked under its Zig hash; a vendored one lives in Ghostty's tree.
        let dir = match (project["hash"].as_str(), project["path"].as_str()) {
            (Some(hash), _) => vendor.join("ghostty-deps").join(hash),
            (None, Some(path)) => ghostty.join(path),
            (None, None) => return Err(format!("{}: {name} has neither a hash nor a path", report_path.display())),
        };
        let mut files = licence_files(&dir)?;
        let supplement = supplements.join(name);
        if supplement.is_dir() {
            files.extend(licence_files(&supplement)?);
        }
        // `A AND B` owes a text for each; `A OR B` is used under one of them.
        let licence = project["license"].as_str().unwrap_or_default();
        let owed = licence.split(" AND ").count();
        if files.len() < owed {
            return Err(format!(
                "{name} ({licence}) is linked into libghostty-vt and owes {owed} licence text(s); {} has {}: \
                 put the missing ones in {} (notices/README.md)",
                dir.display(),
                files.len(),
                supplement.display()
            ));
        }
        let version = project["version"].as_str().map(|v| format!(" {v}")).unwrap_or_default();
        let licence = if licence.is_empty() { String::new() } else { format!(": {licence}") };
        out.push_str(&native_entry(&format!("{name}{version}{licence}"), &files)?);
        linked += 1;
    }
    if linked == 0 {
        return Err(format!("{}: no project is marked linked", report_path.display()));
    }
    out.push_str(&native_entry("Zig standard library and compiler-rt", &[vendor.join("zig/LICENSE")])?);
    Ok((out, linked))
}

/// How many crates a notices text lists (a crate under two licences is listed under each).
fn crates_listed(notices: &str) -> usize {
    let lines: std::collections::BTreeSet<&str> = notices.lines().filter(|line| line.starts_with(CRATE_LINE)).collect();
    lines.len()
}

/// The crates' part: runs cargo-about into `file` and returns its text and how many crates it
/// lists.
fn crates_notices(about: &str, host: &str, file: &Path) -> Result<(String, usize), String> {
    let status = Command::new(about)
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

/// Writes the notices of this checkout's g3d-termd and g3d to `out`; returns how many crates and
/// how many native projects they list. Runs from the checkout's root.
fn notices(about: &str, out: &Path) -> Result<(usize, usize), String> {
    use std::os::unix::fs::PermissionsExt;
    if !Path::new("about.toml").is_file() || !Path::new("vendor").is_dir() {
        return Err("no about.toml and vendor/ here: run from the checkout's root, after tools/vendor.sh".to_owned());
    }
    let rustc = Command::new("rustc").arg("-vV").output().map_err(|e| format!("rustc -vV: {e}"))?;
    let rustc = String::from_utf8_lossy(&rustc.stdout).into_owned();
    let host = rustc
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or("rustc -vV names no host to list dependencies for")?;
    let (native, linked) = native_notices(Path::new("vendor"), Path::new("notices"))?;

    // cargo-about writes beside `out`, and the whole text is written under a second name and
    // renamed over `out`: a failure leaves no half of a notices file, and neither of the two.
    let crates_file = PathBuf::from(format!("{}.crates", out.display()));
    let crates = crates_notices(about, host, &crates_file);
    let _ = std::fs::remove_file(&crates_file);
    let (crates_text, crates) = crates?;
    let whole = PathBuf::from(format!("{}.new", out.display()));
    // A document for whoever receives the binaries: readable whatever umask wrote it.
    std::fs::write(&whole, format!("{}\n\n{native}", crates_text.trim_end()))
        .and_then(|()| std::fs::set_permissions(&whole, std::fs::Permissions::from_mode(0o644)))
        .and_then(|()| std::fs::rename(&whole, out))
        .map_err(|e| {
            let _ = std::fs::remove_file(&whole);
            format!("{}: {e}", out.display())
        })?;
    Ok((crates, linked))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["verify", key, file, sig] => match verify(key, Path::new(file), Path::new(sig)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("g3d-vendor: signature check failed: {e}");
                ExitCode::FAILURE
            }
        },
        ["notices", about, out] => match notices(about, Path::new(out)) {
            Ok((crates, linked)) => {
                println!("g3d-vendor: {crates} crates and {linked} native projects listed in {out}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("g3d-vendor: no notices written: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CRATE_LINE, crates_listed, native_notices, verify};
    use std::path::{Path, PathBuf};

    // minisign-verify's own prehashed vector: key E7620F1842B4E81F signing "test" as file:test.
    const KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const SIG: &str = "untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==
";

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g3d-vendor-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(d: &std::path::Path, name: &str, bytes: &[u8]) -> (PathBuf, PathBuf) {
        let file = d.join(name);
        let sig = d.join(format!("{name}.minisig"));
        std::fs::write(&file, bytes).unwrap();
        std::fs::write(&sig, SIG).unwrap();
        (file, sig)
    }

    #[test]
    fn good_signature_passes() {
        let d = dir("good");
        let (file, sig) = write(&d, "test", b"test");
        assert_eq!(verify(KEY, &file, &sig), Ok(()));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn changed_bytes_fail() {
        let d = dir("bytes");
        let (file, sig) = write(&d, "test", b"Test");
        let err = verify(KEY, &file, &sig).unwrap_err();
        assert!(err.contains("signature verification failed"), "{err}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn another_files_signature_fails() {
        let d = dir("name");
        let (file, sig) = write(&d, "other", b"test");
        let err = verify(KEY, &file, &sig).unwrap_err();
        assert!(err.contains("does not name other"), "{err}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn another_key_fails() {
        let d = dir("key");
        let (file, sig) = write(&d, "test", b"test");
        // Zig's key: a real key, not the one that made this signature.
        let err = verify("RWSGOq2NVecA2UPNdBUZykf1CCb147pkmdtYxgb3Ti+JO/wCYvhbAb/U", &file, &sig).unwrap_err();
        assert!(err.contains("key"), "{err}");
        std::fs::remove_dir_all(d).unwrap();
    }

    /// A vendor/ with Ghostty, Zig and the third-party `report`; `licensed` names the package
    /// directories (under ghostty-deps/, or a path in Ghostty's tree) that get a licence file.
    fn vendor(tag: &str, report: &str, licensed: &[&str]) -> PathBuf {
        let v = dir(tag);
        let put = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        put(v.join("ghostty/LICENSE"), "ghostty licence text\n");
        put(v.join("zig/LICENSE"), "zig licence text\n");
        put(v.join("ghostty/deps/libghostty-vt-third-party.json"), report);
        for package in licensed {
            if let Some(project) = package.strip_prefix("notices:") {
                put(v.join("notices").join(project).join("LICENSE_extra"), &format!("{project} supplement text\n"));
                continue;
            }
            let package_dir = if package.contains('/') {
                v.join("ghostty").join(package)
            } else {
                v.join("ghostty-deps").join(package)
            };
            put(package_dir.join("LICENSE-MIT"), &format!("{package} mit text\n"));
            put(package_dir.join("README.md"), "not a licence\n");
        }
        v
    }

    const REPORT: &str = r#"{"third_party": [
        {"name": "fetched", "version": "1.2.0", "hash": "hash-of-fetched", "license": "Apache-2.0 OR MIT", "use": "linked"},
        {"name": "invendor", "version": "9.0.0", "path": "pkg/invendor/vendor", "license": "MIT", "use": "linked"},
        {"name": "buildtool", "version": "0.1.0", "hash": "hash-of-buildtool", "license": "MIT", "use": "build"}
    ]}"#;

    #[test]
    fn linked_projects_are_listed_with_their_licence_text_and_build_only_ones_are_not() {
        let v = vendor("linked", REPORT, &["hash-of-fetched", "pkg/invendor/vendor", "hash-of-buildtool"]);
        let (text, linked) = native_notices(&v, &v.join("notices")).unwrap();
        assert_eq!(linked, 2);
        for expected in [
            "Ghostty (libghostty-vt)",
            "ghostty licence text",
            "fetched 1.2.0: Apache-2.0 OR MIT",
            "[LICENSE-MIT]\nhash-of-fetched mit text",
            "invendor 9.0.0: MIT",
            "pkg/invendor/vendor mit text",
            "Zig standard library and compiler-rt",
            "zig licence text",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        assert!(!text.contains("buildtool") && !text.contains("not a licence"), "{text}");
        std::fs::remove_dir_all(v).unwrap();
    }

    #[test]
    fn a_linked_project_without_a_licence_file_is_an_error() {
        let v = vendor("unlicensed", REPORT, &["hash-of-fetched"]);
        std::fs::create_dir_all(v.join("ghostty/pkg/invendor/vendor")).unwrap();
        let err = native_notices(&v, &v.join("notices")).unwrap_err();
        assert!(err.contains("invendor (MIT) is linked") && err.contains("owes 1 licence text"), "{err}");
        std::fs::remove_dir_all(v).unwrap();
    }

    /// `A AND B` owes two texts: one file in the package is a gap, and notices/<project>/ fills it.
    #[test]
    fn a_licence_with_and_owes_a_text_for_each_term() {
        const BOTH: &str = r#"{"third_party": [
            {"name": "tables", "version": "0.2.0", "hash": "hash-of-tables", "license": "MIT AND Unicode-3.0", "use": "linked"}
        ]}"#;
        let v = vendor("and-gap", BOTH, &["hash-of-tables"]);
        let err = native_notices(&v, &v.join("notices")).unwrap_err();
        assert!(err.contains("tables (MIT AND Unicode-3.0)") && err.contains("owes 2 licence text"), "{err}");
        std::fs::remove_dir_all(v).unwrap();

        let v = vendor("and-filled", BOTH, &["hash-of-tables", "notices:tables"]);
        let (text, linked) = native_notices(&v, &v.join("notices")).unwrap();
        assert_eq!(linked, 1);
        assert!(text.contains("hash-of-tables mit text"), "{text}");
        assert!(text.contains("[LICENSE_extra]\ntables supplement text"), "{text}");
        std::fs::remove_dir_all(v).unwrap();
    }

    /// A project the report marks some third way is not skipped as if it were build-only.
    #[test]
    fn a_use_that_is_neither_linked_nor_build_is_an_error() {
        let report = r#"{"third_party": [{"name": "odd", "hash": "h", "license": "MIT", "use": "runtime"}]}"#;
        let v = vendor("use", report, &["h"]);
        let err = native_notices(&v, &v.join("notices")).unwrap_err();
        assert!(err.contains("odd has use Some(\"runtime\")"), "{err}");
        std::fs::remove_dir_all(v).unwrap();
    }

    #[test]
    fn a_report_that_links_nothing_or_is_missing_is_an_error() {
        let v = vendor("nothing", r#"{"third_party": [{"name": "buildtool", "hash": "h", "use": "build"}]}"#, &["h"]);
        let err = native_notices(&v, &v.join("notices")).unwrap_err();
        assert!(err.contains("no project is marked linked"), "{err}");
        std::fs::remove_file(v.join("ghostty/deps/libghostty-vt-third-party.json")).unwrap();
        let err = native_notices(&v, &v.join("notices")).unwrap_err();
        assert!(err.contains("libghostty-vt-third-party.json"), "{err}");
        std::fs::remove_dir_all(v).unwrap();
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
