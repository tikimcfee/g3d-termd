//! Reaching a namespace's daemon, starting it when none is running (DESIGN.md, "Who
//! starts it").

use crate::client::{Client, ClientError, Probe};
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
/// `timeout` (non-blocking connect + handshake).
pub fn connect_timeout(target: &Target, name: &str, timeout: Duration) -> Result<Client, ClientError> {
    Client::connect_timeout(&target.socket(), name, timeout)
}

/// Probes the target's daemon with a non-blocking connect and handshake bounded by `timeout`
/// (normal directory rules; bare relative socket paths keep the standard client behaviour).
pub fn probe(target: &Target, name: &str, timeout: Duration) -> Probe {
    Client::probe(&target.socket(), name, timeout, false)
}

/// Strict probe for `g3d upgrade --holder --rescue`: verifies the socket directory (even for a
/// bare relative socket path via `.`), uses a non-blocking connect bounded by `timeout`, and
/// distinguishes a verified `brain_failed` or backlog/handshake timeout from all other errors.
pub fn probe_rescue(target: &Target, name: &str, timeout: Duration) -> Probe {
    Client::probe(&target.socket(), name, timeout, true)
}

/// What a holder advertises in `<socket>.holder` while it runs (under its own exclusive `fcntl`
/// write lock).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderRescue {
    pub pid: i32,
    pub instance: Option<String>,
    pub version: String,
    pub upgrades: u64,
}

/// Checks whether the live holder serving `socket` advertises rescue re-exec (`SIGUSR1`).
///
/// Opens `socket`'s parent directory with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, verifies via
/// `fstat` that it is owned by this uid with mode `0700`, and opens `<base>.lock` and
/// `<base>.holder` through `openat(dirfd, ..., O_NOFOLLOW)`. Verifies `<base>.lock` is
/// exclusively `flock`-locked and queries `<base>.holder` read-only with `F_OFD_GETLK` (Linux) or
/// `F_GETLK` (macOS) — taking no lock on `.holder` so the holder never contends with clients —
/// requiring an exclusive `F_WRLCK` (and `l_pid == lock_pid` on macOS), matching pids, and
/// `"rescue": "USR1"`.
pub fn check_holder_rescue(socket: &Path) -> Result<HolderRescue, String> {
    use rustix::fs::{FlockOperation, Mode, OFlags};
    use std::ffi::OsString;
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let uid = rustix::process::getuid().as_raw();
    let (dirfd, base) = crate::client::open_verified_socket_dir(socket, uid).map_err(|e| e.to_string())?;

    let sibling = |suffix: &str| -> OsString {
        let mut s = base.clone();
        s.push(suffix);
        s
    };

    let open_sibling = |name: &OsString, what: &str| -> Result<std::fs::File, String> {
        let fd = rustix::fs::openat(&dirfd, name, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW, Mode::empty())
            .map_err(|e| format!("{what} ({}): {e}", Path::new(name).display()))?;
        Ok(std::fs::File::from(fd))
    };

    let lock_name = sibling(".lock");
    let mut lock_file = open_sibling(&lock_name, "namespace lock")?;
    match rustix::fs::flock(&lock_file, FlockOperation::NonBlockingLockShared) {
        Err(rustix::io::Errno::AGAIN) => {}
        Ok(()) => {
            return Err(format!("namespace lock ({}) is not locked by a live holder", Path::new(&lock_name).display()));
        }
        Err(e) => return Err(format!("lock check on namespace lock ({}): {e}", Path::new(&lock_name).display())),
    }
    let mut lock_text = String::new();
    lock_file
        .read_to_string(&mut lock_text)
        .map_err(|e| format!("read namespace lock ({}): {e}", Path::new(&lock_name).display()))?;
    let lock_pid: i32 =
        lock_text.trim().parse().map_err(|_| format!("{} names no holder pid", Path::new(&lock_name).display()))?;
    if lock_pid <= 0 {
        return Err(format!("{} holds invalid pid {lock_pid}", Path::new(&lock_name).display()));
    }

    let info_name = sibling(".holder");
    let mut info_file = open_sibling(&info_name, "holder rescue advertisement")?;
    // Read-only lock query: takes NO lock on `.holder`, so the holder never contends with probes.
    // SAFETY: zeroed libc::flock is valid; fields are set by name.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    fl.l_start = 0;
    fl.l_len = 0;
    fl.l_pid = 0;
    #[cfg(target_os = "linux")]
    const GETLK: libc::c_int = libc::F_OFD_GETLK;
    #[cfg(not(target_os = "linux"))]
    const GETLK: libc::c_int = libc::F_GETLK;
    // SAFETY: valid open fd and initialized flock struct.
    if unsafe { libc::fcntl(info_file.as_raw_fd(), GETLK, &mut fl) } == -1 {
        let e = io::Error::last_os_error();
        return Err(format!("lock check on holder rescue advertisement ({}): {e}", Path::new(&info_name).display()));
    }
    if fl.l_type != libc::F_WRLCK as libc::c_short {
        return Err(format!(
            "holder rescue advertisement ({}) is not exclusively locked by a live holder",
            Path::new(&info_name).display()
        ));
    }
    #[cfg(not(target_os = "linux"))]
    if fl.l_pid != lock_pid {
        return Err(format!(
            "holder rescue advertisement ({}) is locked by pid {}, but {} names pid {lock_pid}",
            Path::new(&info_name).display(),
            fl.l_pid,
            Path::new(&lock_name).display()
        ));
    }

    let mut info_text = String::new();
    info_file
        .read_to_string(&mut info_text)
        .map_err(|e| format!("read holder rescue advertisement ({}): {e}", Path::new(&info_name).display()))?;
    let v: serde_json::Value = serde_json::from_str(info_text.trim())
        .map_err(|e| format!("parse {}: {e}", Path::new(&info_name).display()))?;
    let info_pid = v.get("pid").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32;
    if info_pid != lock_pid {
        return Err(format!(
            "{} names pid {info_pid}, but {} names pid {lock_pid}",
            Path::new(&info_name).display(),
            Path::new(&lock_name).display()
        ));
    }
    let rescue = v.get("rescue").and_then(serde_json::Value::as_str).unwrap_or("");
    if rescue != "USR1" {
        return Err(format!("{} does not advertise SIGUSR1 rescue (got {rescue:?})", Path::new(&info_name).display()));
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
/// On Linux, opens a pidfd for the advertised pid, re-verifies the directory and both locks while
/// the pidfd pins that process identity, and sends `SIGUSR1` via `pidfd_send_signal(2)`, closing
/// the check-to-kill PID-reuse window. On other platforms (e.g. macOS, which has no pidfd), checks
/// once and signals via `kill(2)`.
pub fn signal_holder_rescue(socket: &Path) -> Result<HolderRescue, String> {
    signal_holder_rescue_with(socket, || {})
}

fn signal_holder_rescue_with(socket: &Path, after_pidfd: impl FnOnce()) -> Result<HolderRescue, String> {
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
        after_pidfd();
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
        after_pidfd();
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

/// Outcome of [`reconnect`]: a fresh connection to the same namespace, an intentional namespace
/// exit (`ERROR exiting`), or an error ending the ride.
pub enum Reconnect {
    /// Connected to a brain of the same namespace.
    Connected(Box<Client>),
    /// The namespace answered `ERROR exiting`: it is leaving on purpose and nothing will listen.
    Exiting(g3d_wire::WireError),
    /// Could not reconnect (nothing listening, different namespace instance, or `window` expired).
    Failed(String),
}

/// Reconnects after a connection to the brain ended, by the one rule every client follows
/// (PROTOCOL.md "Restarts"): after `ERROR restart` (`planned`) at once, with up to 100 ms of
/// jitter; after a dropped connection with backoff, 100 ms doubling to 2 s; for up to `window`.
/// `ERROR exiting` means the namespace is leaving on purpose ([`Reconnect::Exiting`]); nothing
/// listening or a different `instance` ends the ride ([`Reconnect::Failed`], a sentence for a
/// person). On [`Reconnect::Connected`], the caller re-subscribes by id.
pub fn reconnect(target: &Target, name: &str, planned: bool, instance: Option<&str>, window: Duration) -> Reconnect {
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
                return Reconnect::Failed("a different namespace answers: the terminals this followed are gone".into());
            }
            Ok(c) => return Reconnect::Connected(Box::new(c)),
            Err(ClientError::Wire(e)) if e.code == g3d_wire::code::EXITING => {
                return Reconnect::Exiting(e);
            }
            Err(e) if not_running(&e) => {
                return Reconnect::Failed("nothing listens any more: the namespace and its terminals are gone".into());
            }
            Err(e) if Instant::now() >= until => {
                return Reconnect::Failed(format!("no termd engine answered for {window:?}: {e}"));
            }
            Err(_) => {}
        }
        wait = (wait * 2).clamp(Duration::from_millis(100), Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{FlockOperation, Mode, OFlags};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::process::{Child, Stdio};

    fn mkdtemp(prefix: &str) -> PathBuf {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let tmpl = CString::new(format!("/tmp/{prefix}-XXXXXX")).unwrap();
        let mut buf = tmpl.into_bytes_with_nul();
        // SAFETY: mutable NUL-terminated mkdtemp template.
        let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
        assert!(!ptr.is_null(), "mkdtemp failed: {}", io::Error::last_os_error());
        buf.pop();
        PathBuf::from(std::ffi::OsStr::from_bytes(&buf))
    }

    /// Child process helper used by the cross-process fcntl/flock tests below (does nothing in an
    /// ordinary test run).
    #[test]
    fn holder_lock_helper() {
        if std::env::var_os("G3D_TEST_LOCK_HELPER").is_none() {
            return;
        }
        let pid = std::process::id();
        let mut kept: Vec<std::fs::File> = Vec::new();
        if let Ok(lock_path) = std::env::var("G3D_TEST_LOCK_PATH")
            && !lock_path.is_empty()
        {
            let fd = rustix::fs::open(
                Path::new(&lock_path),
                OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .unwrap();
            let mut f = std::fs::File::from(fd);
            rustix::fs::flock(&f, FlockOperation::NonBlockingLockExclusive).unwrap();
            f.set_len(0).unwrap();
            let body = std::env::var("G3D_TEST_LOCK_BODY").unwrap_or_else(|_| format!("{pid}\n"));
            write!(f, "{}", body.replace("$PID", &pid.to_string())).unwrap();
            kept.push(f);
        }
        if let Ok(info_path) = std::env::var("G3D_TEST_INFO_PATH")
            && !info_path.is_empty()
        {
            let fd = rustix::fs::open(
                Path::new(&info_path),
                OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            )
            .unwrap();
            let mut f = std::fs::File::from(fd);
            let mode = std::env::var("G3D_TEST_INFO_MODE").unwrap_or_else(|_| "wrlck".into());
            if mode == "wrlck" || mode == "rdlck" {
                let mut fl: libc::flock = unsafe { std::mem::zeroed() };
                fl.l_type = if mode == "wrlck" { libc::F_WRLCK } else { libc::F_RDLCK } as libc::c_short;
                fl.l_whence = libc::SEEK_SET as libc::c_short;
                #[cfg(target_os = "linux")]
                const SETLK: libc::c_int = libc::F_OFD_SETLK;
                #[cfg(not(target_os = "linux"))]
                const SETLK: libc::c_int = libc::F_SETLK;
                let rc = unsafe { libc::fcntl(f.as_raw_fd(), SETLK, &fl) };
                assert_eq!(rc, 0, "fcntl {mode} failed: {}", io::Error::last_os_error());
            }
            if let Ok(body) = std::env::var("G3D_TEST_INFO_BODY") {
                f.set_len(0).unwrap();
                write!(f, "{}", body.replace("$PID", &pid.to_string())).unwrap();
            }
            kept.push(f);
        }
        println!("READY {pid}");
        let _ = io::stdout().flush();
        let mut buf = [0u8; 16];
        while io::stdin().read(&mut buf).unwrap_or(0) > 0 {}
        drop(kept);
    }

    struct LockChild {
        child: Child,
        pid: i32,
    }

    impl LockChild {
        fn spawn(lock_path: Option<&Path>, info_path: Option<&Path>, info_mode: &str, info_body: Option<&str>) -> Self {
            let exe = std::env::current_exe().unwrap();
            let mut cmd = Command::new(exe);
            cmd.args(["--exact", "start::tests::holder_lock_helper", "--nocapture"])
                .env("G3D_TEST_LOCK_HELPER", "1")
                .env("G3D_TEST_INFO_MODE", info_mode)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            if let Some(p) = lock_path {
                cmd.env("G3D_TEST_LOCK_PATH", p);
            }
            if let Some(p) = info_path {
                cmd.env("G3D_TEST_INFO_PATH", p);
            }
            if let Some(b) = info_body {
                cmd.env("G3D_TEST_INFO_BODY", b);
            }
            let mut child = cmd.spawn().unwrap();
            let stdout = child.stdout.take().unwrap();
            let mut guard = LockChild { child, pid: 0 };
            let mut line = String::new();
            let mut reader = BufReader::new(stdout);
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "lock helper exited before READY");
                if let Some(rest) = line.trim().strip_prefix("READY ") {
                    guard.pid = rest.parse().unwrap();
                    return guard;
                }
            }
        }
    }

    impl Drop for LockChild {
        fn drop(&mut self) {
            let _ = self.child.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn check_holder_rescue_requires_locked_matching_advertisement() {
        let dir = mkdtemp("g3d-rescue-unit");
        let sock = dir.join("termd-test.sock");
        let lock_path = PathBuf::from(format!("{}.lock", sock.display()));
        let info_path = PathBuf::from(format!("{}.holder", sock.display()));

        // 1. Missing lock and advertisement: refused.
        assert!(check_holder_rescue(&sock).is_err());

        // 2. Older holder: .lock locked, no .holder file -> refused.
        {
            let _h = LockChild::spawn(Some(&lock_path), None, "none", None);
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("holder rescue advertisement"), "{err}");
        }

        // 3. Stale unlocked .holder (even with matching pid!) -> refused.
        {
            let _h = LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "none",
                Some(r#"{"pid":$PID,"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("not exclusively locked"), "{err}");
        }

        // 4. Shared read lock (F_RDLCK) on .holder is NOT enough -> refused.
        {
            let _h = LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "rdlck",
                Some(r#"{"pid":$PID,"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("not exclusively locked"), "{err}");
        }

        // 5. Locked .holder with mismatched pid -> refused.
        {
            let _h = LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "wrlck",
                Some(r#"{"pid":99999999,"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("names pid"), "{err}");
        }

        // 6. Locked .holder with unknown rescue value -> refused.
        {
            let _h = LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "wrlck",
                Some(r#"{"pid":$PID,"instance":"abc","rescue":"USR2","version":"g3d-termd/0.1.0","upgrades":0}"#),
            );
            let err = check_holder_rescue(&sock).unwrap_err();
            assert!(err.contains("does not advertise SIGUSR1"), "{err}");
        }

        // 7. Locked .lock + exclusively locked .holder with matching pid and USR1 -> accepted.
        {
            let h = LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "wrlck",
                Some(r#"{"pid":$PID,"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":2}"#),
            );
            let info = check_holder_rescue(&sock).unwrap();
            assert_eq!(info.pid, h.pid);
            assert_eq!(info.instance.as_deref(), Some("abc"));
            assert_eq!(info.upgrades, 2);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_holder_rescue_rejects_unsafe_socket_dir() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let base = mkdtemp("g3d-rescue-unsafe");
        let dir755 = base.join("d755");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir755).unwrap();
        let sock = dir755.join("termd-test.sock");
        let lock_path = PathBuf::from(format!("{}.lock", sock.display()));
        let info_path = PathBuf::from(format!("{}.holder", sock.display()));
        let _h = LockChild::spawn(
            Some(&lock_path),
            Some(&info_path),
            "wrlck",
            Some(r#"{"pid":$PID,"instance":"abc","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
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

        drop(_h);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signal_holder_rescue_rejects_holder_change_after_pidfd_open() {
        let dir = mkdtemp("g3d-rescue-pidfd");
        let sock = dir.join("termd-test.sock");
        let lock_path = PathBuf::from(format!("{}.lock", sock.display()));
        let info_path = PathBuf::from(format!("{}.holder", sock.display()));

        let mut holder_a = LockChild::spawn(
            Some(&lock_path),
            Some(&info_path),
            "wrlck",
            Some(r#"{"pid":$PID,"instance":"inst-a","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
        );
        let mut holder_b: Option<LockChild> = None;

        // Between pidfd_open(holder_a.pid) and the re-check, unlink the old files and have a
        // different holder process lock fresh .lock/.holder files: signal_holder_rescue_with must
        // abort with "holder changed" and deliver SIGUSR1 to NEITHER holder_a nor holder_b.
        let err = signal_holder_rescue_with(&sock, || {
            let _ = std::fs::remove_file(&lock_path);
            let _ = std::fs::remove_file(&info_path);
            holder_b = Some(LockChild::spawn(
                Some(&lock_path),
                Some(&info_path),
                "wrlck",
                Some(r#"{"pid":$PID,"instance":"inst-b","rescue":"USR1","version":"g3d-termd/0.1.0","upgrades":0}"#),
            ));
        })
        .unwrap_err();
        assert!(err.contains("holder changed"), "{err}");

        std::thread::sleep(Duration::from_millis(100));
        assert!(holder_a.child.try_wait().unwrap().is_none(), "holder_a must not have been signaled");
        assert!(holder_b.as_mut().unwrap().child.try_wait().unwrap().is_none(), "holder_b must not have been signaled");

        drop(holder_b);
        drop(holder_a);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
