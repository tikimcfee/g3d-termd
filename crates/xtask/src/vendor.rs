//! Fills vendor/ with what the workspace builds libghostty-vt from: the libghostty-vt release
//! source and deps tarballs, and this host's Zig. `make` runs it before every build; it returns
//! at once when vendor/ already holds the pins below.
//!
//! Downloads are kept once per user, in `$XDG_CACHE_HOME/termd/vendor/` (when it is unset,
//! `$HOME/Library/Caches` on macOS, `$HOME/.cache` elsewhere), so every checkout and worktree
//! fills from it with no download; each checkout gets its own vendor/ (gitignored, real
//! directories). The network is needed once per user and pin.
//!
//! Every file is checked each time it is unpacked, cached or not: its pinned SHA-256 (Zig's from
//! ziglang.org/download/index.json), then its minisign signature (Ghostty's and Zig's published
//! keys), whose trusted comment must name the file. What is unpacked is the bytes that were
//! checked. A failed check unpacks nothing and removes the bad cached copy.
//!
//! vendor/.pins records what vendor/ holds; a changed pin here unpacks vendor/ anew. The
//! libghostty build script reruns on its env (the paths in .cargo/config.toml), not on vendor/'s
//! files: a libghostty-vt bump comes with libghostty-rs's rev (Cargo.toml), which rebuilds it.

use minisign_verify::{PublicKey, Signature};
use sha2::{Digest as _, Sha256};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const GHOSTTY_VERSION: &str = "1.0.1";
const ZIG_VERSION: &str = "0.17.0";
const GHOSTTY_KEY: &str = "RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV";
const ZIG_KEY: &str = "RWSGOq2NVecA2UPNdBUZykf1CCb147pkmdtYxgb3Ti+JO/wCYvhbAb/U";
const GHOSTTY_SRC_SHA256: &str = "333dfce97641ef9b536bb9e08907ad86abaaada50e8f7417b70d9284adef37aa";
const GHOSTTY_DEPS_SHA256: &str = "91a4e10960a52bf5bf4b15aa2a2cddaff8a89d6cd903d3055bda4fd17de3356d";

/// Zig's name for this host, and the SHA-256 of its build.
fn zig_host() -> Result<(&'static str, &'static str), String> {
    use std::env::consts::{ARCH, OS};
    match (OS, ARCH) {
        ("linux", "x86_64") => Ok(("x86_64-linux", "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026")),
        ("linux", "aarch64") => {
            Ok(("aarch64-linux", "9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8"))
        }
        ("macos", "aarch64") => {
            Ok(("aarch64-macos", "b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a"))
        }
        ("macos", "x86_64") => Ok(("x86_64-macos", "4f9a1c5269aa17ebda5e6d3c2b89d6cbf36f7d2b22a0306e9ab98f25f95529c6")),
        _ => Err(format!("no Zig build pinned for {OS} on {ARCH} (pinned: x86_64/aarch64 Linux, arm64/x86_64 macOS)")),
    }
}

/// One pinned tarball: where it comes from, what it must be, and what it becomes in vendor/.
struct Download {
    /// Its directory in the per-user cache.
    cache: PathBuf,
    name: String,
    /// The directory it is published in.
    url: String,
    key: &'static str,
    sha256: String,
    /// tar's flag for its compression.
    unzip: &'static str,
    /// Its one top-level directory, and that directory's name in vendor/.
    top: String,
    to: &'static str,
}

fn cache_dir() -> Result<PathBuf, String> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("XDG_CACHE_HOME")
        .or_else(|| {
            let kept = if cfg!(target_os = "macos") { "Library/Caches" } else { ".cache" };
            Some(var("HOME")?.join(kept))
        })
        .map(|dir| dir.join("termd/vendor"))
        .ok_or_else(|| "neither XDG_CACHE_HOME nor HOME is set: nowhere to keep the downloads".to_owned())
}

fn downloads(cache: &Path, zig_host: &str, zig_sha256: &str) -> [Download; 3] {
    let ghostty = |part: &str, sha256: &str, to| Download {
        cache: cache.join(format!("libghostty-vt-{GHOSTTY_VERSION}")),
        name: format!("libghostty-vt-{GHOSTTY_VERSION}{part}.tar.gz"),
        url: format!("https://release.files.ghostty.org/libghostty-vt/{GHOSTTY_VERSION}"),
        key: GHOSTTY_KEY,
        sha256: sha256.to_owned(),
        unzip: "-z",
        top: format!("libghostty-vt-{GHOSTTY_VERSION}{part}"),
        to,
    };
    let zig = format!("zig-{zig_host}-{ZIG_VERSION}");
    [
        ghostty("", GHOSTTY_SRC_SHA256, "ghostty"),
        ghostty("-deps", GHOSTTY_DEPS_SHA256, "ghostty-deps"),
        Download {
            cache: cache.join(format!("zig-{ZIG_VERSION}")),
            name: format!("{zig}.tar.xz"),
            url: format!("https://ziglang.org/download/{ZIG_VERSION}"),
            key: ZIG_KEY,
            sha256: zig_sha256.to_owned(),
            unzip: "-J",
            top: zig,
            to: "zig",
        },
    ]
}

/// Checks `bytes` against a minisign signature: made by `key`, over these bytes (a prehashed
/// signature: both Ghostty and Zig sign so), with a trusted comment naming the file
/// (`file:<name>`, so a signature over another release's file doesn't pass).
fn verify(key: &str, name: &str, bytes: &[u8], signature: &str) -> Result<(), String> {
    let key = PublicKey::from_base64(key).map_err(|e| format!("public key {key}: {e}"))?;
    let signature = Signature::decode(signature).map_err(|e| format!("{name}.minisig: {e}"))?;
    let comment = signature.trusted_comment();
    if !comment.split('\t').any(|field| field == format!("file:{name}")) {
        return Err(format!("{name}.minisig: its trusted comment ({comment}) does not name {name}"));
    }
    key.verify(bytes, &signature, false).map_err(|e| format!("{name}: {e}"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// Fetches `url` to `to` with curl, over TLS only.
fn curl(url: &str, to: &Path) -> Result<(), String> {
    println!("vendor: fetching {url}");
    let status = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--tlsv1.2", "--retry", "3", "-o"])
        .arg(to)
        .arg(url)
        .status()
        .map_err(|e| format!("cannot run curl, which fetches libghostty-vt and Zig: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("curl failed ({status})")) }
}

impl Download {
    /// The bytes of `file`, checked: the pin, then the signature beside it.
    fn checked(&self, file: &Path, signature: &Path) -> Result<Vec<u8>, String> {
        let bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if got != self.sha256 {
            return Err(format!("SHA-256 mismatch for {}: expected {}, got {got}", self.name, self.sha256));
        }
        let signature = fs::read_to_string(signature).map_err(|e| format!("{}: {e}", signature.display()))?;
        verify(self.key, &self.name, &bytes, &signature)
            .map_err(|e| format!("signature check failed: {e} (minisign key {})", self.key))?;
        Ok(bytes)
    }

    /// The checked tarball, from the cache or fetched into it.
    fn get(&self, fetch: &dyn Fn(&str, &Path) -> Result<(), String>) -> Result<Vec<u8>, String> {
        let file = self.cache.join(&self.name);
        let signature = with_suffix(&file, ".minisig");
        let url = format!("{}/{}", self.url, self.name);
        if file.is_file() && signature.is_file() {
            return self.checked(&file, &signature).map_err(|e| {
                let _ = fs::remove_file(&file);
                let _ = fs::remove_file(&signature);
                format!("{e}\n  The cached {} was removed. Run make again to fetch it anew from {url}", file.display())
            });
        }
        fs::create_dir_all(&self.cache).map_err(|e| format!("{}: {e}", self.cache.display()))?;
        let parts = [with_suffix(&signature, ".part"), with_suffix(&file, ".part")];
        let fetched = fetch(&format!("{url}.minisig"), &parts[0])
            .and_then(|()| fetch(&url, &parts[1]))
            .map_err(|e| {
                format!(
                    "download failed: {url}: {e}\n  The network is needed once per user; later builds fill from the \
                     cache.\n  Run make again to retry, or put the file and its .minisig there yourself, as {}",
                    file.display()
                )
            })
            .and_then(|()| {
                self.checked(&parts[1], &parts[0]).map_err(|e| {
                    format!(
                        "{e}\n  Nothing was cached or unpacked. Run make again to retry; a second failure means \
                         {url} is not the pinned file."
                    )
                })
            })
            .and_then(|bytes| {
                fs::rename(&parts[0], &signature)
                    .and_then(|()| fs::rename(&parts[1], &file))
                    .map_err(|e| format!("cannot keep {}: {e}", file.display()))?;
                Ok(bytes)
            });
        if fetched.is_err() {
            for part in &parts {
                let _ = fs::remove_file(part);
            }
        }
        fetched
    }

    /// Unpacks the checked `bytes` to `vendor/<to>`.
    fn unpack(&self, bytes: &[u8], vendor: &Path) -> Result<(), String> {
        let failed = |e: String| format!("could not unpack {}: {e}", self.name);
        let mut tar = Command::new("tar")
            .args(["-x", self.unzip, "-f", "-", "-C"])
            .arg(vendor)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("cannot run tar: {e}")))?;
        // Dropped after the write, which is how tar sees the end. tar's own status says more
        // than a broken pipe does.
        let wrote = tar.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(bytes));
        let status = tar.wait().map_err(|e| failed(e.to_string()))?;
        if !status.success() {
            return Err(failed(format!("tar failed ({status})")));
        }
        wrote.map_err(|e| failed(e.to_string()))?;
        fs::rename(vendor.join(&self.top), vendor.join(self.to))
            .map_err(|e| failed(format!("no {}/ in it: {e}", self.top)))
    }
}

/// Fills `root`'s vendor/, unless it holds these pins already.
pub fn fill(root: &Path) -> Result<(), String> {
    let (zig_host, zig_sha256) = zig_host()?;
    let vendor = root.join("vendor");
    if vendor.is_symlink() {
        return Err(format!(
            "{} is a link. vendor/ is this checkout's own directory now, filled from the per-user download cache. \
             Remove the link (what it points at stays) and run make again.",
            vendor.display()
        ));
    }
    let pins = format!(
        "libghostty-vt {GHOSTTY_VERSION} {GHOSTTY_SRC_SHA256} {GHOSTTY_DEPS_SHA256}\n\
         zig {ZIG_VERSION} {zig_host} {zig_sha256}\n"
    );
    let filled = || fs::read_to_string(vendor.join(".pins")).is_ok_and(|held| held == pins);
    if filled() {
        return Ok(());
    }
    let cache = cache_dir()?;
    fs::create_dir_all(&cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    // One fill at a time per user; released when this process ends, however it ends.
    let lock = File::create(cache.join("fill.lock")).map_err(|e| format!("{}: {e}", cache.display()))?;
    lock.lock().map_err(|e| format!("cannot lock {}: {e}", cache.display()))?;
    if filled() {
        return Ok(());
    }

    println!(
        "vendor: filling vendor/ (libghostty-vt {GHOSTTY_VERSION}, Zig {ZIG_VERSION} {zig_host}) from {}",
        cache.display()
    );
    let mut checked = Vec::new();
    for download in downloads(&cache, zig_host, zig_sha256) {
        let bytes = download.get(&curl)?;
        checked.push((download, bytes));
    }
    // A fresh vendor/; .pins, written last, says it is whole.
    let io = |e: std::io::Error| format!("{}: {e}", vendor.display());
    if vendor.exists() {
        fs::remove_dir_all(&vendor).map_err(io)?;
    }
    fs::create_dir_all(&vendor).map_err(io)?;
    for (download, bytes) in &checked {
        download.unpack(bytes, &vendor)?;
    }
    let zig = Command::new(vendor.join("zig/zig")).arg("version").output();
    let zig = zig.map_err(|e| format!("cannot run {}/zig/zig: {e}", vendor.display()))?;
    let version = String::from_utf8_lossy(&zig.stdout);
    if version.trim() != ZIG_VERSION {
        return Err(format!("the Zig in {}/zig says it is {:?}, not {ZIG_VERSION}", vendor.display(), version.trim()));
    }
    fs::write(vendor.join(".pins"), &pins).map_err(io)?;
    println!("vendor: vendor/ ready, every file checked against its pinned SHA-256 and minisign signature");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    // minisign-verify's own prehashed vector: key E7620F1842B4E81F signing "test" as file:test.
    const KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const SIG: &str = "untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==
";
    /// SHA-256 of "test".
    const PIN: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-vendor-{tag}-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn download(cache: &Path) -> Download {
        Download {
            cache: cache.to_path_buf(),
            name: "test".to_owned(),
            url: "https://example.invalid/1".to_owned(),
            key: KEY,
            sha256: PIN.to_owned(),
            unzip: "-z",
            top: "top-1".to_owned(),
            to: "tool",
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_signature_holds_for_one_key_one_name_and_one_content() {
        assert_eq!(verify(KEY, "test", b"test", SIG), Ok(()));
        let bytes = verify(KEY, "test", b"Test", SIG).unwrap_err();
        assert!(bytes.contains("signature verification failed"), "{bytes}");
        let name = verify(KEY, "other", b"test", SIG).unwrap_err();
        assert!(name.contains("does not name other"), "{name}");
        // Zig's key: a real key, not the one that made this signature.
        let key = verify(ZIG_KEY, "test", b"test", SIG).unwrap_err();
        assert!(key.contains("key"), "{key}");
    }

    #[test]
    fn a_fetched_file_is_kept_once_checked_and_then_needs_no_network() {
        let d = dir("fetch");
        let asked = RefCell::new(Vec::new());
        let fetch = |url: &str, to: &Path| {
            asked.borrow_mut().push(url.to_owned());
            fs::write(to, if url.ends_with(".minisig") { SIG } else { "test" }).map_err(|e| e.to_string())
        };
        assert_eq!(download(&d).get(&fetch).unwrap(), b"test");
        assert_eq!(*asked.borrow(), ["https://example.invalid/1/test.minisig", "https://example.invalid/1/test"]);
        assert_eq!(names(&d), ["test", "test.minisig"]);
        let offline = |_: &str, _: &Path| Err("offline".to_owned());
        assert_eq!(download(&d).get(&offline).unwrap(), b"test");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_file_that_fails_its_check_is_never_kept() {
        let d = dir("bad");
        let serve = |bytes: &'static str| {
            move |url: &str, to: &Path| {
                fs::write(to, if url.ends_with(".minisig") { SIG } else { bytes }).map_err(|e| e.to_string())
            }
        };
        let err = download(&d).get(&serve("tampered")).unwrap_err();
        assert!(err.contains("SHA-256 mismatch") && err.contains("not the pinned file"), "{err}");
        assert_eq!(names(&d), [""; 0]);

        // A pin that matches the bytes does not stand in for the signature.
        let mut wrong_pin = download(&d);
        wrong_pin.sha256 = Sha256::digest("tampered").iter().map(|b| format!("{b:02x}")).collect();
        let err = wrong_pin.get(&serve("tampered")).unwrap_err();
        assert!(err.contains("signature check failed"), "{err}");
        assert_eq!(names(&d), [""; 0]);

        // Nor is a cached copy that went bad, and the network is not asked in the same run.
        fs::write(d.join("test"), "rotted").unwrap();
        fs::write(d.join("test.minisig"), SIG).unwrap();
        let err = download(&d).get(&serve("test")).unwrap_err();
        assert!(err.contains("SHA-256 mismatch") && err.contains("was removed"), "{err}");
        assert_eq!(names(&d), [""; 0]);

        let err = download(&d).get(&|_: &str, _: &Path| Err("offline".to_owned())).unwrap_err();
        assert!(err.contains("download failed") && err.contains("offline"), "{err}");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_tarball_becomes_its_directory_in_vendor() {
        let d = dir("unpack");
        fs::create_dir_all(d.join("top-1/sub")).unwrap();
        fs::write(d.join("top-1/sub/file"), "held").unwrap();
        let packed = Command::new("tar").args(["-czf", "-", "-C"]).arg(&d).arg("top-1").output().unwrap().stdout;
        let vendor = d.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        download(&d).unpack(&packed, &vendor).unwrap();
        assert_eq!(fs::read_to_string(vendor.join("tool/sub/file")).unwrap(), "held");

        let err = download(&d).unpack(b"not a tarball", &vendor).unwrap_err();
        assert!(err.contains("could not unpack test"), "{err}");
        let mut other = download(&d);
        other.top = "top-2".to_owned();
        assert!(other.unpack(&packed, &vendor).unwrap_err().contains("no top-2/ in it"));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_linked_vendor_is_refused() {
        let d = dir("link");
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("vendor")).unwrap();
        assert!(fill(&d).unwrap_err().contains("is a link"));
        fs::remove_dir_all(d).unwrap();
    }
}
