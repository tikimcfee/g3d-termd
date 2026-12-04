//! Reaching a namespace's daemon, starting it when none is running (DESIGN.md, "Who
//! starts it").

use crate::client::{Client, ClientError};
use crate::paths;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Which daemon: a namespace (its socket by the paths rule) or an explicit socket path.
#[derive(Clone, Debug)]
pub enum Target {
    Ns(String),
    Socket(PathBuf),
}

impl Target {
    pub fn socket(&self) -> PathBuf {
        match self {
            Target::Ns(ns) => paths::socket_path(ns),
            Target::Socket(p) => p.clone(),
        }
    }

    fn termd_args(&self) -> Vec<String> {
        match self {
            Target::Ns(ns) => vec!["--ns".into(), ns.clone()],
            Target::Socket(p) => vec!["--socket".into(), p.display().to_string()],
        }
    }

    fn log(&self) -> PathBuf {
        match self {
            Target::Ns(ns) => paths::log_path(ns),
            Target::Socket(p) => PathBuf::from(format!("{}.log", p.display())),
        }
    }
}

/// `g3d-termd` next to this executable, else on `PATH`.
pub fn find_termd() -> Result<PathBuf, String> {
    let mut looked = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("g3d-termd");
        if p.is_file() {
            return Ok(p);
        }
        looked.push(p.display().to_string());
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("g3d-termd");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    looked.push("$PATH".into());
    Err(format!("no g3d-termd binary (looked at {})", looked.join(", ")))
}

/// Connects to the target's daemon, without starting one.
pub fn connect(target: &Target, name: &str) -> Result<Client, ClientError> {
    Client::connect(&target.socket(), name)
}

/// Connects to the target's daemon, failing with `TimedOut` if `WELCOME` does not arrive within
/// `timeout`.
pub fn connect_timeout(target: &Target, name: &str, timeout: Duration) -> Result<Client, ClientError> {
    Client::connect_timeout(&target.socket(), name, timeout)
}

/// What a holder advertises in `<socket>.holder` while it runs (under its own exclusive `flock`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderRescue {
    pub pid: i32,
    pub instance: Option<String>,
    pub version: String,
    pub upgrades: u64,
}

/// Checks whether the live holder serving `socket` advertises rescue re-exec (`SIGUSR1`).
///
/// First verifies that `socket`'s parent directory is a real `0700` directory owned by this uid
/// (refusing symlinked, group/world-accessible, or foreign directories). Then verifies that both
/// `<socket>.lock` and `<socket>.holder` are exclusively `flock`-locked by a live process, their
/// pids match, and `<socket>.holder` names `"rescue": "USR1"`. This guarantees we never send
/// `SIGUSR1` to an older holder whose default action for `SIGUSR1` kills every shell, even if a
/// stale `.holder` file was left behind or a PID was reused.
pub fn check_holder_rescue(socket: &Path) -> Result<HolderRescue, String> {
    use rustix::fs::{FlockOperation, Mode, OFlags};
    use std::io::Read;

    let uid = rustix::process::getuid().as_raw();
    crate::client::check_socket_parent(socket, uid).map_err(|e| e.to_string())?;

    let open_locked = |path: &Path, what: &str| -> Result<String, String> {
        let fd = rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|e| format!("{what} ({}): {e}", path.display()))?;
        let mut f = std::fs::File::from(fd);
        match rustix::fs::flock(&f, FlockOperation::NonBlockingLockShared) {
            Err(rustix::io::Errno::AGAIN) => {}
            Ok(()) => return Err(format!("{what} ({}) is not locked by a live holder", path.display())),
            Err(e) => return Err(format!("lock check on {what} ({}): {e}", path.display())),
        }
        let mut s = String::new();
        f.read_to_string(&mut s).map_err(|e| format!("read {what} ({}): {e}", path.display()))?;
        Ok(s)
    };

    let lock_path = PathBuf::from(format!("{}.lock", socket.display()));
    let lock_text = open_locked(&lock_path, "namespace lock")?;
    let lock_pid: i32 = lock_text.trim().parse().map_err(|_| format!("{} names no holder pid", lock_path.display()))?;
    if lock_pid <= 0 {
        return Err(format!("{} holds invalid pid {lock_pid}", lock_path.display()));
    }

    let info_path = PathBuf::from(format!("{}.holder", socket.display()));
    let info_text = open_locked(&info_path, "holder rescue advertisement")?;
    let v: serde_json::Value =
        serde_json::from_str(info_text.trim()).map_err(|e| format!("parse {}: {e}", info_path.display()))?;
    let info_pid = v.get("pid").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
    if info_pid != lock_pid {
        return Err(format!(
            "{} names pid {info_pid}, but {} names pid {lock_pid}",
            info_path.display(),
            lock_path.display()
        ));
    }
    let rescue = v.get("rescue").and_then(serde_json::Value::as_str).unwrap_or("");
    if rescue != "USR1" {
        return Err(format!("{} does not advertise SIGUSR1 rescue (got {rescue:?})", info_path.display()));
    }
    Ok(HolderRescue {
        pid: lock_pid,
        instance: v.get("instance").and_then(serde_json::Value::as_str).map(str::to_owned),
        version: v.get("version").and_then(serde_json::Value::as_str).unwrap_or("?").to_owned(),
        upgrades: v.get("upgrades").and_then(serde_json::Value::as_u64).unwrap_or(0),
    })
}

/// Verifies that the live holder serving `socket` advertises `SIGUSR1` rescue and sends it
/// `SIGUSR1`.
///
/// On Linux, opens a pidfd for the advertised pid, re-verifies the directory and both `flock`s
/// while the pidfd pins that process identity, and sends `SIGUSR1` via `pidfd_send_signal(2)`,
/// closing the check-to-kill PID-reuse window. On other platforms (e.g. macOS, which has no
/// pidfd), checks once and signals via `kill(2)`.
pub fn signal_holder_rescue(socket: &Path) -> Result<HolderRescue, String> {
    let info = check_holder_rescue(socket)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: pidfd_open(2) of the advertised pid; returns an O_CLOEXEC fd on success.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, info.pid as libc::c_int, 0 as libc::c_uint) };
        if raw < 0 {
            let e = io::Error::last_os_error();
            return Err(format!("pidfd_open(pid {}): {e}", info.pid));
        }
        // SAFETY: raw is a newly opened pidfd owned exclusively here.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        // Re-check both locks while the pidfd pins the process identity: if the holder died and
        // its pid was reused before pidfd_open, the re-check fails or names a different holder.
        let recheck = check_holder_rescue(socket)?;
        if recheck.pid != info.pid || recheck.instance != info.instance {
            return Err(format!(
                "holder changed while verifying rescue (was pid {}, now pid {})",
                info.pid, recheck.pid
            ));
        }
        // SAFETY: pidfd is a valid open pidfd; NULL siginfo delivers plain SIGUSR1.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGUSR1,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            )
        };
        if rc != 0 {
            let e = io::Error::last_os_error();
            return Err(format!("SIGUSR1 to holder pid {} (pidfd): {e}", recheck.pid));
        }
        Ok(recheck)
    }
    #[cfg(not(target_os = "linux"))]
    {
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(info.pid).ok_or_else(|| format!("bad holder pid {}", info.pid))?,
            rustix::process::Signal::USR1,
        )
        .map_err(|e| format!("SIGUSR1 to holder pid {}: {e}", info.pid))?;
        Ok(info)
    }
}

/// Nothing listens at the socket: the namespace is gone (or never was).
pub fn not_running(e: &ClientError) -> bool {
    matches!(e, ClientError::Io(io) if matches!(io.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

/// Connects, starting the daemon (`g3d-termd <target> --daemon`) if nothing listens, then
/// retrying for up to 3 s. Fails loud with the daemon log's tail.
pub fn connect_or_start(target: &Target, name: &str, termd: Option<&Path>) -> Result<Client, String> {
    match connect(target, name) {
        Ok(c) => return Ok(c),
        Err(e) if not_running(&e) => {}
        Err(e) => return Err(format!("termd at {}: {e}", target.socket().display())),
    }
    let bin = match termd {
        Some(p) => p.to_path_buf(),
        None => find_termd()?,
    };
    let out = Command::new(&bin)
        .args(target.termd_args())
        .arg("--daemon")
        .output()
        .map_err(|e| format!("start {}: {e}", bin.display()))?;
    // A daemon that lost the race to another starter fails at the lock; the winner serves.
    let started_msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut wait = Duration::from_millis(20);
    loop {
        match connect(target, name) {
            Ok(c) => return Ok(c),
            Err(e) if not_running(&e) && Instant::now() < deadline => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(250));
            }
            Err(e) => {
                let log = target.log();
                let tail = std::fs::read_to_string(&log)
                    .map(|s| {
                        s.lines().rev().take(10).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "termd did not come up at {} ({e}); {} exited {}{}; log {}:\n{tail}",
                    target.socket().display(),
                    bin.display(),
                    out.status,
                    if started_msg.is_empty() { String::new() } else { format!(": {started_msg}") },
                    log.display()
                ));
            }
        }
    }
}

/// How long a client rides a restart of termd's engine before giving up (DESIGN.md, "Riding a
/// restart": 30 s covers a crash restart and the first crash-loop retries).
pub const RECONNECT_WINDOW: Duration = Duration::from_secs(30);

/// Reconnects after a connection to the brain ended, by the one rule every client follows
/// (PROTOCOL.md "Restarts"): after `ERROR restart` (`planned`) at once, with up to 100 ms of
/// jitter; after a dropped connection with backoff, 100 ms doubling to 2 s; for up to `window`.
/// Nothing listening means the namespace is gone; a different `instance` is a new namespace.
/// Both end the ride (`Err`, a sentence for a person). The caller re-subscribes by id.
pub fn reconnect(
    target: &Target,
    name: &str,
    planned: bool,
    instance: Option<&str>,
    window: Duration,
) -> Result<Client, String> {
    let until = Instant::now() + window;
    let jitter = Duration::from_nanos(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos() as u64)
            % 100_000_000,
    );
    let mut wait = if planned { jitter } else { Duration::from_millis(100) };
    loop {
        std::thread::sleep(wait);
        match connect(target, name) {
            Ok(c) if instance.is_some() && c.welcome.instance.as_deref() != instance => {
                return Err("a different namespace answers: the terminals this followed are gone".into());
            }
            Ok(c) => return Ok(c),
            Err(e) if not_running(&e) => {
                return Err("nothing listens any more: the namespace and its terminals are gone".into());
            }
            Err(e) if Instant::now() >= until => return Err(format!("no termd engine answered for {window:?}: {e}")),
            Err(_) => {}
        }
        wait = (wait * 2).clamp(Duration::from_millis(100), Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{FlockOperation, Mode, OFlags};
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;

    fn lock_file(path: &Path, body: &str) -> std::fs::File {
        let fd = rustix::fs::open(path, OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC, Mode::from_raw_mode(0o600))
            .unwrap();
        let mut f = std::fs::File::from(fd);
        rustix::fs::flock(&f, FlockOperation::NonBlockingLockExclusive).unwrap();
        f.set_len(0).unwrap();
        write!(f, "{body}").unwrap();
        f
    }

    #[test]
    fn check_holder_rescue_requires_locked_matching_advertisement() {
        let dir = PathBuf::from(format!("/tmp/g3d-rescue-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
        let sock = dir.join("termd-test.sock");
        let lock_path = PathBuf::from(format!("{}.lock", sock.display()));
        let info_path = PathBuf::from(format!("{}.holder", sock.display()));
        let pid = std::process::id() as i32;

        // 1. Missing lock and advertisement: refused.
        assert!(check_holder_rescue(&sock).is_err());

        // 2. Older holder: .lock locked, no .holder file -> refused.
        let _lock = lock_file(&lock_path, &format!("{pid}\n"));
        let err = check_holder_rescue(&sock).unwrap_err();
        assert!(err.contains("holder rescue advertisement"), "{err}");

        // 3. Stale unlocked .holder (even with matching pid!) -> refused.
        std::fs::write(
            &info_path,
            format!(r#"{{"pid":{pid},"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}}"#),
        )
        .unwrap();
        let err = check_holder_rescue(&sock).unwrap_err();
        assert!(err.contains("not locked"), "{err}");

        // 4. Locked .holder with mismatched pid -> refused.
        {
            let _wrong = lock_file(
                &info_path,
                &format!(
                    r#"{{"pid":{},"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}}"#,
                    pid + 1
                ),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("names pid"), "{err}");
        }

        // 5. Locked .holder with unknown rescue value -> refused.
        {
            let _wrong = lock_file(
                &info_path,
                &format!(
                    r#"{{"pid":{pid},"instance":"abc","rescue":"USR2","version":"g3d-termd/0.1.0","upgrades":0}}"#
                ),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("does not advertise SIGUSR1"), "{err}");
        }

        // 6. Locked .lock + locked .holder with matching pid and USR1 -> accepted.
        {
            let _good = lock_file(
                &info_path,
                &format!(
                    r#"{{"pid":{pid},"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":2}}"#
                ),
            );
            let info = check_holder_rescue(&sock).unwrap();
            assert_eq!(info.pid, pid);
            assert_eq!(info.instance.as_deref(), Some("abc"));
            assert_eq!(info.upgrades, 2);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_holder_rescue_rejects_unsafe_socket_dir() {
        use std::os::unix::fs::PermissionsExt;
        let base = PathBuf::from(format!("/tmp/g3d-rescue-unsafe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir755 = base.join("d755");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir755).unwrap();
        let sock = dir755.join("termd-test.sock");
        let lock_path = PathBuf::from(format!("{}.lock", sock.display()));
        let info_path = PathBuf::from(format!("{}.holder", sock.display()));
        let pid = std::process::id() as i32;
        let _lock = lock_file(&lock_path, &format!("{pid}\n"));
        let _info = lock_file(
            &info_path,
            &format!(r#"{{"pid":{pid},"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}}"#),
        );
        // Valid 0700 dir passes.
        assert!(check_holder_rescue(&sock).is_ok());

        // Weakening permissions to 0755 must cause check_holder_rescue to refuse even when both
        // locks are held with matching pid.
        std::fs::set_permissions(&dir755, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = check_holder_rescue(&sock).unwrap_err();
        assert!(err.contains("unsafe mode"), "{err}");

        // A symlinked directory pointing to a valid 0700 dir must also be refused.
        std::fs::set_permissions(&dir755, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("sym");
        std::os::unix::fs::symlink(&dir755, &link).unwrap();
        let err = check_holder_rescue(&link.join("termd-test.sock")).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
