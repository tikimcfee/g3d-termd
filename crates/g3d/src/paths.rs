//! Where a namespace's socket and log live (docs/DESIGN.md, "One daemon per
//! namespace"). glyph3d-js's relay (its cli/termd.go) follows the same rule.
//!
//! - socket: `$G3D_TERMD_DIR/termd-<ns>.sock`, else `/run/user/<uid>/g3d/termd-<ns>.sock` when
//!   that runtime directory is the user's, else `/tmp/g3d-<uid>/termd-<ns>.sock`. Found from the
//!   uid, never from `$XDG_RUNTIME_DIR` or `$TMPDIR`: a relay or daemon started from a stripped
//!   environment (`env -i`, cron, a service manager) must find the socket the desktop's `g3d`
//!   finds, as tmux's `/tmp/tmux-<uid>` doesn't vary with the session either.
//! - log: `$G3D_TERMD_DIR/termd-<ns>.log`, else `$XDG_STATE_HOME/g3d/termd-<ns>.log`, else
//!   `$HOME/.local/state/g3d/termd-<ns>.log`
//!
//! `G3D_TERMD_DIR` keeps a test's daemons, sockets and logs in its own scratch directory.

use std::path::{Path, PathBuf};

pub const DEFAULT_NS: &str = "default";

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub use g3d_wire::{MAX_SOCKET_PATH_BYTES, validate_name};

/// Checks that `path` is non-empty and fits within [`MAX_SOCKET_PATH_BYTES`].
pub fn check_socket_path_len(path: &Path) -> Result<(), String> {
    let bytes = path.as_os_str().as_encoded_bytes().len();
    if bytes == 0 {
        return Err("termd socket path must not be empty".to_owned());
    }
    if bytes > MAX_SOCKET_PATH_BYTES {
        return Err(format!(
            "termd socket path {} is {bytes} bytes, exceeding the {MAX_SOCKET_PATH_BYTES}-byte Unix socket limit",
            path.display()
        ));
    }
    Ok(())
}

fn is_owned_private_dir(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    m.file_type().is_dir() && m.uid() == uid && m.permissions().mode() & 0o077 == 0
}

/// logind's (pam_systemd's) runtime directory for this user, `/run/user/<uid>`, when it exists and
/// is this user's alone (owned, nothing for group or others): found from the uid, never from
/// `$XDG_RUNTIME_DIR`, so a client or daemon started from a stripped environment (`env -i`, cron,
/// a service manager) finds what the desktop's do.
pub fn user_runtime_dir() -> Option<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    is_owned_private_dir(&dir, uid).then_some(dir)
}

/// The directory sockets live in: `$G3D_TERMD_DIR` (an explicit choice, as tmux's
/// `TMUX_TMPDIR`), else [`socket_dir_for`] this user.
pub fn socket_dir() -> PathBuf {
    env_dir("G3D_TERMD_DIR").unwrap_or_else(|| socket_dir_for(user_runtime_dir(), rustix::process::getuid().as_raw()))
}

/// The rule without the override: the user's runtime directory's `g3d`, else `/tmp/g3d-<uid>`.
pub fn socket_dir_for(runtime: Option<PathBuf>, uid: u32) -> PathBuf {
    runtime.map(|d| d.join("g3d")).unwrap_or_else(|| PathBuf::from(format!("/tmp/g3d-{uid}")))
}

/// The socket of namespace `ns`.
pub fn socket_path(ns: &str) -> PathBuf {
    socket_dir().join(format!("termd-{ns}.sock"))
}

/// Every live `termd-*.sock` Unix domain socket in `dir`, sorted deterministically.
/// Returns an empty list when `dir` does not exist; ignores regular files, directories,
/// symlinks, and non-matching names.
pub fn discover_sockets(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    use std::os::unix::fs::FileTypeExt as _;

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut sockets = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if !name_str.starts_with("termd-") || !name_str.ends_with(".sock") || name_str.len() <= "termd-.sock".len() {
            continue;
        }
        let path = entry.path();
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
            sockets.push(path);
        }
    }
    sockets.sort();
    Ok(sockets)
}

/// The daemon log of namespace `ns`.
pub fn log_path(ns: &str) -> PathBuf {
    let dir = env_dir("G3D_TERMD_DIR")
        .or_else(|| env_dir("XDG_STATE_HOME").map(|d| d.join("g3d")))
        .or_else(|| env_dir("HOME").map(|h| h.join(".local/state/g3d")))
        .unwrap_or_else(socket_dir);
    dir.join(format!("termd-{ns}.log"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_directory_comes_from_the_uid() {
        assert_eq!(socket_dir_for(Some("/run/user/1000".into()), 1000), PathBuf::from("/run/user/1000/g3d"));
        assert_eq!(socket_dir_for(None, 501), PathBuf::from("/tmp/g3d-501"));
    }

    #[test]
    fn runtime_dir_must_be_real_0700_dir_owned_by_uid() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let uid = rustix::process::getuid().as_raw();
        let base = std::env::temp_dir().join(format!("g3d-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base).unwrap();

        let ok = base.join("ok");
        std::fs::DirBuilder::new().mode(0o700).create(&ok).unwrap();
        assert!(is_owned_private_dir(&ok, uid));
        assert!(!is_owned_private_dir(&ok, uid.wrapping_add(1)));

        let link = base.join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(!is_owned_private_dir(&link, uid));

        let open = base.join("open");
        std::fs::DirBuilder::new().mode(0o700).create(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!is_owned_private_dir(&open, uid));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn socket_path_length_guard_and_validate_name_reexport() {
        assert!(validate_name("namespace", "agents").is_ok());
        assert!(validate_name("namespace", "bad/ns").is_err());

        assert!(check_socket_path_len(Path::new("")).unwrap_err().contains("must not be empty"));
        let exact = PathBuf::from(format!("/{}", "a".repeat(MAX_SOCKET_PATH_BYTES - 1)));
        assert_eq!(exact.as_os_str().len(), MAX_SOCKET_PATH_BYTES);
        assert!(check_socket_path_len(&exact).is_ok());

        let too_long = PathBuf::from(format!("/{}", "a".repeat(MAX_SOCKET_PATH_BYTES)));
        assert_eq!(too_long.as_os_str().len(), MAX_SOCKET_PATH_BYTES + 1);
        let err = check_socket_path_len(&too_long).unwrap_err();
        assert!(err.contains("exceeding the 100-byte Unix socket limit"), "{err}");
    }

    #[test]
    fn discover_sockets_finds_sorted_unix_sockets_and_ignores_other_entries() {
        use std::os::unix::net::UnixListener;

        let base = std::env::temp_dir().join(format!("g3d-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // Missing dir returns empty Ok.
        assert_eq!(discover_sockets(&base).unwrap(), Vec::<PathBuf>::new());

        std::fs::create_dir_all(&base).unwrap();
        // Empty dir returns empty Ok.
        assert_eq!(discover_sockets(&base).unwrap(), Vec::<PathBuf>::new());

        let sock_b = base.join("termd-b.sock");
        let sock_a = base.join("termd-a.sock");
        let other = base.join("other.sock");
        let _lb = UnixListener::bind(&sock_b).unwrap();
        let _la = UnixListener::bind(&sock_a).unwrap();
        let _lo = UnixListener::bind(&other).unwrap();
        let _lempty = UnixListener::bind(base.join("termd-.sock")).unwrap();
        std::fs::write(base.join("termd-file.sock"), b"not a socket").unwrap();
        std::os::unix::fs::symlink(&sock_a, base.join("termd-link.sock")).unwrap();

        assert_eq!(discover_sockets(&base).unwrap(), vec![sock_a, sock_b]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
