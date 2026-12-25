//! The release build of g3d-termd and g3d, and its install.
//!
//! The binaries name no path into the machine that built them: they are bundled into releases
//! that leave it. The panic locations of registry dependencies are absolute paths under the home
//! directory (141 strings in one g3d-termd, measured 2026-12-21), so the build remaps the home,
//! cargo's home, the target directory and this checkout with `--remap-path-prefix`, and the
//! toolchain's own sources to the name its prebuilt standard library already gives them
//! (`/rustc/<commit hash>`; the release, for a toolchain built without one). The flags go in as a
//! `--config`: cargo joins `target.*.rustflags` with a host's own (a `build.rustflags` beside one
//! is dropped whole), while RUSTFLAGS in the environment would replace them, so it is unset for
//! this build. Then both binaries are read back, and neither is installed when one still names
//! the home directory, cargo's home, the target directory or the checkout.

use crate::notices::NOTICES_FILE;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

const BINS: [&str; 2] = ["g3d-termd", "g3d"];
const ARM64_TARGET: &str = "aarch64-unknown-linux-musl";

/// The places on this machine a source file can sit.
struct Machine {
    home: PathBuf,
    cargo_home: PathBuf,
    target: PathBuf,
    checkout: PathBuf,
    /// The toolchain's own sources, when they are installed.
    rust_src: Option<PathBuf>,
    /// rustc's commit hash, or its release.
    rust_id: String,
}

/// What `rustc -vV` calls this toolchain.
fn rust_id(version: &str) -> Option<&str> {
    ["commit-hash: ", "release: "]
        .iter()
        .filter_map(|key| version.lines().find_map(|line| line.strip_prefix(key)))
        .map(str::trim)
        .find(|id| !id.is_empty() && *id != "unknown")
}

/// Whether `bytes` holds `text` anywhere.
fn holds(bytes: &[u8], text: &str) -> bool {
    let text = text.as_bytes();
    let Some(&first) = text.first() else { return false };
    let mut rest = bytes;
    while let Some(at) = rest.iter().position(|&b| b == first) {
        if rest[at..].starts_with(text) {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

impl Machine {
    fn discover(root: &Path) -> Result<Self, String> {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let home = var("HOME")
            .map(PathBuf::from)
            .filter(|home| home.parent().is_some())
            .ok_or("HOME is unset or /, so there is no home directory to keep out of the binaries")?;
        let rustc = |args: &[&str]| {
            let out = Command::new("rustc").args(args).current_dir(root).output();
            let out = out.map_err(|e| format!("cannot run rustc: {e}"))?;
            Ok::<_, String>(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let rust_src = PathBuf::from(rustc(&["--print", "sysroot"])?).join("lib/rustlib/src/rust");
        Ok(Self {
            cargo_home: var("CARGO_HOME").map_or_else(|| home.join(".cargo"), PathBuf::from),
            target: root.join(var("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into())),
            checkout: root.to_path_buf(),
            rust_src: rust_src.is_dir().then_some(rust_src),
            rust_id: rust_id(&rustc(&["-vV"])?).ok_or("rustc -vV names no version")?.to_owned(),
            home,
        })
    }

    /// `--config` for the remapped build. rustc applies the last prefix that matches, so the
    /// widest path comes first.
    fn remap_config(&self) -> String {
        let toolchain = self.rust_src.iter().map(|src| (src, format!("/rustc/{}", self.rust_id)));
        let flags: Vec<String> = [(&self.home, "~".to_owned()), (&self.cargo_home, "~/.cargo".to_owned())]
            .into_iter()
            .chain(toolchain)
            .chain([(&self.target, "target".to_owned()), (&self.checkout, ".".to_owned())])
            .map(|(from, to)| format!("--remap-path-prefix={}={to}", from.display()))
            .map(|flag| format!("\"{}\"", flag.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect();
        format!("target.\"cfg(all())\".rustflags=[{}]", flags.join(", "))
    }

    /// `Err` when `bin` cannot be read or names a place on this machine.
    fn read_back(&self, bin: &Path) -> Result<(), String> {
        let bytes = fs::read(bin).map_err(|e| format!("cannot read {} to check it: {e}", bin.display()))?;
        let places = [
            Some(self.home.as_path()),
            Some(self.cargo_home.as_path()),
            self.rust_src.as_deref(),
            Some(self.target.as_path()),
            Some(self.checkout.as_path()),
        ];
        match places.into_iter().flatten().find(|place| holds(&bytes, &place.display().to_string())) {
            Some(place) => Err(format!("{} names {}: not installed", bin.display(), place.display())),
            None => Ok(()),
        }
    }
}

/// Copies `src` beside `dst` and renames it over. A running daemon holds g3d-termd ("text file
/// busy" for a copy onto it); a rename leaves its inode running, and the next start (or
/// `g3d upgrade`) gets the new one.
fn replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    let mut name = dst.file_name().unwrap_or_default().to_owned();
    name.push(".new");
    let new = dst.with_file_name(name);
    match fs::remove_file(&new) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot remove stale {}: {e}", new.display())),
    }
    fs::copy(src, &new).and_then(|_| fs::rename(&new, dst)).map_err(|e| {
        let _ = fs::remove_file(&new);
        format!("cannot copy {} to {}: {e}", src.display(), dst.display())
    })
}

/// Builds both programs, reads them back, and only then installs them into `bindir`.
pub fn install(root: &Path, bindir: &Path) -> Result<(), String> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err("g3d-termd is built on Linux and macOS only (no PTYs elsewhere; docs/DESIGN.md)".to_owned());
    }
    let machine = Machine::discover(root)?;
    let status = Command::new("cargo")
        .current_dir(root)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args(["build", "--release", "--locked"])
        .args(BINS.iter().flat_map(|bin| ["-p", bin]))
        .args(["--config", &machine.remap_config()])
        .status()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !status.success() {
        return Err(format!("the release build failed ({status})"));
    }
    let built = BINS.map(|bin| machine.target.join("release").join(bin));
    built.iter().try_for_each(|bin| machine.read_back(bin))?;

    fs::create_dir_all(bindir).map_err(|e| format!("cannot create {}: {e}", bindir.display()))?;
    // The notices describe the build they were written after.
    let notices = bindir.join(NOTICES_FILE);
    match fs::remove_file(&notices) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(format!("cannot remove {}: {e}", notices.display()));
        }
        _ => {}
    }
    for (src, bin) in built.iter().zip(BINS) {
        replace_file(src, &bindir.join(bin))?;
        println!("installed {}", bindir.join(bin).display());
    }
    Ok(())
}

/// Find `zig` inside uv's `cargo-zigbuild` tool environment when `zig` is not on `PATH`.
/// Checks `$UV_TOOL_DIR`, `$XDG_DATA_HOME/uv/tools`, and `$HOME/.local/share/uv/tools` in order,
/// preferring `<root>/cargo-zigbuild/bin/zig` and then deterministic sorted traversal.
fn uv_zig_in(uv_tool_dir: Option<&Path>, xdg_data_home: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = uv_tool_dir.filter(|p| !p.as_os_str().is_empty()) {
        roots.push(d.join("cargo-zigbuild"));
    }
    if let Some(d) = xdg_data_home.filter(|p| !p.as_os_str().is_empty()) {
        roots.push(d.join("uv/tools/cargo-zigbuild"));
    }
    roots.push(home.join(".local/share/uv/tools/cargo-zigbuild"));

    for root in roots {
        let direct = root.join("bin/zig");
        if direct.is_file() {
            return Some(direct);
        }
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(dir) else { continue };
            let mut subdirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => subdirs.push(path),
                    Ok(kind) if kind.is_file() && path.file_name() == Some(std::ffi::OsStr::new("zig")) => {
                        files.push(path);
                    }
                    _ => {}
                }
            }
            files.sort();
            if let Some(found) = files.into_iter().next() {
                return Some(found);
            }
            subdirs.sort();
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }
    None
}

fn uv_zig(home: &Path) -> Option<PathBuf> {
    let uv_tool_dir = std::env::var_os("UV_TOOL_DIR").map(PathBuf::from);
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    uv_zig_in(uv_tool_dir.as_deref(), xdg_data_home.as_deref(), home)
}

fn on_path_in(path_env: Option<&std::ffi::OsStr>, program: &str) -> bool {
    path_env.is_some_and(|path| std::env::split_paths(path).any(|dir| dir.join(program).is_file()))
}

fn on_path(program: &str) -> bool {
    on_path_in(std::env::var_os("PATH").as_deref(), program)
}

/// Builds static Linux arm64 (`aarch64-unknown-linux-musl`) `g3d-termd` and `g3d` via
/// `cargo-zigbuild`, reads both back to ensure no machine path leaked, and copies them to `out`.
pub fn arm64(root: &Path, out: &Path) -> Result<(), String> {
    let machine = Machine::discover(root)?;
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .args(["zigbuild", "--release", "--locked", "--target", ARM64_TARGET])
        .args(BINS.iter().flat_map(|bin| ["-p", bin]))
        .args(["--config", &machine.remap_config()]);
    if std::env::var_os("CARGO_ZIGBUILD_ZIG_PATH").is_none() && !on_path("zig") {
        cmd.envs(uv_zig(&machine.home).map(|zig| ("CARGO_ZIGBUILD_ZIG_PATH", zig)));
    }
    let status = cmd.status().map_err(|e| format!("cannot run cargo zigbuild: {e}"))?;
    if !status.success() {
        return Err(format!("the arm64 release build failed ({status})"));
    }
    let built = BINS.map(|bin| machine.target.join(ARM64_TARGET).join("release").join(bin));
    built.iter().try_for_each(|bin| machine.read_back(bin))?;

    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    for (src, bin) in built.iter().zip(BINS) {
        replace_file(src, &out.join(bin))?;
        println!("staged {}", out.join(bin).display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> Machine {
        Machine {
            home: "/srv/me".into(),
            cargo_home: "/opt/cargo".into(),
            target: "/var/tmp/target".into(),
            checkout: "/work/termd".into(),
            rust_src: Some("/opt/rust/src".into()),
            rust_id: "abc123".to_owned(),
        }
    }

    #[test]
    fn a_binary_that_names_this_machine_is_refused() {
        let file = std::env::temp_dir().join(format!("xtask-read-back-{}", std::process::id()));
        let put = |text: &str| fs::write(&file, [b"\xff\0", text.as_bytes(), b"\0\xfe"].concat()).unwrap();
        put("~/.cargo/registry/x.rs ./crates/a.rs target/x.rs /rustc/abc123/library/a.rs /srv/m");
        machine().read_back(&file).unwrap();
        for place in [
            "/srv/me/x.rs",
            "/opt/cargo/registry/x.rs",
            "/opt/rust/src/library/a.rs",
            "/var/tmp/target/x.rs",
            "//work/termd/x.rs",
        ] {
            put(place);
            assert!(machine().read_back(&file).unwrap_err().contains("not installed"), "{place}");
        }
        fs::remove_file(&file).unwrap();
        assert!(machine().read_back(&file).unwrap_err().contains("cannot read"));
    }

    #[test]
    fn the_widest_path_is_remapped_first() {
        assert_eq!(
            machine().remap_config(),
            "target.\"cfg(all())\".rustflags=[\"--remap-path-prefix=/srv/me=~\", \
             \"--remap-path-prefix=/opt/cargo=~/.cargo\", \"--remap-path-prefix=/opt/rust/src=/rustc/abc123\", \
             \"--remap-path-prefix=/var/tmp/target=target\", \"--remap-path-prefix=/work/termd=.\"]"
        );
    }

    #[test]
    fn a_toolchain_is_named_by_its_commit_or_its_release() {
        assert_eq!(rust_id("commit-hash: 88d9e12ae\nrelease: 1.98.0"), Some("88d9e12ae"));
        assert_eq!(rust_id("commit-hash: unknown\nrelease: 1.98.0"), Some("1.98.0"));
        assert_eq!(rust_id(""), None);
    }

    #[test]
    fn uv_zig_and_on_path_locate_binaries_deterministically() {
        let base = std::env::temp_dir().join(format!("xtask-uv-zig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let xdg = base.join("xdg");
        let uv_dir = base.join("uv-tools");
        let path_dir = base.join("bin");
        fs::create_dir_all(&path_dir).unwrap();

        assert_eq!(uv_zig_in(None, None, &home), None);
        assert!(!on_path_in(Some(path_dir.as_os_str()), "zig"));

        // Falls back to $HOME/.local/share/uv/tools/cargo-zigbuild nested layout.
        let home_zig = home.join(".local/share/uv/tools/cargo-zigbuild/lib/ziglang/zig");
        fs::create_dir_all(home_zig.parent().unwrap()).unwrap();
        fs::write(&home_zig, b"").unwrap();
        assert_eq!(uv_zig_in(None, None, &home), Some(home_zig.clone()));

        // XDG_DATA_HOME outranks $HOME/.local/share.
        let xdg_zig = xdg.join("uv/tools/cargo-zigbuild/bin/zig");
        fs::create_dir_all(xdg_zig.parent().unwrap()).unwrap();
        fs::write(&xdg_zig, b"").unwrap();
        assert_eq!(uv_zig_in(None, Some(&xdg), &home), Some(xdg_zig.clone()));

        // UV_TOOL_DIR outranks XDG_DATA_HOME and $HOME.
        let uv_zig_path = uv_dir.join("cargo-zigbuild/bin/zig");
        fs::create_dir_all(uv_zig_path.parent().unwrap()).unwrap();
        fs::write(&uv_zig_path, b"").unwrap();
        assert_eq!(uv_zig_in(Some(&uv_dir), Some(&xdg), &home), Some(uv_zig_path));

        // on_path_in detects a file in PATH directories.
        let bin_zig = path_dir.join("zig");
        fs::write(&bin_zig, b"").unwrap();
        assert!(on_path_in(Some(path_dir.as_os_str()), "zig"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn replace_file_removes_stale_readonly_staging_file_before_copy() {
        use std::os::unix::fs::PermissionsExt;

        struct RemoveDir(PathBuf);
        impl Drop for RemoveDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("xtask-replace-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let _guard = RemoveDir(dir.clone());

        let src = dir.join("src-bin");
        let dst = dir.join("g3d-termd");
        let stale_new = dir.join("g3d-termd.new");
        fs::write(&src, b"new-binary").unwrap();
        fs::write(&dst, b"old-binary").unwrap();
        fs::write(&stale_new, b"stale-readonly").unwrap();
        fs::set_permissions(&stale_new, fs::Permissions::from_mode(0o444)).unwrap();

        replace_file(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new-binary");
        assert!(!stale_new.exists());

        // Fresh install when neither dst nor dst.new exists yet also works.
        let fresh_dst = dir.join("g3d");
        replace_file(&src, &fresh_dst).unwrap();
        assert_eq!(fs::read(&fresh_dst).unwrap(), b"new-binary");
        assert!(!dir.join("g3d.new").exists());
    }
}
