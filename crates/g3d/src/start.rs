//! Reaching a namespace's daemon, starting it when none is running (DESIGN.md, "Who
//! starts it").

use crate::client::{Client, ClientError, Probe, check_socket_parent, connect_nonblocking, verify_peer_uid};
use crate::paths;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Locates `g3d-termd`:
/// 1. `$G3D_TERMD_BIN` when set non-empty (fails loud if missing or non-executable)
/// 2. Beside the current executable (`<exe_dir>/g3d-termd`)
/// 3. `$PATH`
/// 4. `~/.local/bin/g3d-termd` and `~/.cargo/bin/g3d-termd`
/// 5. Standard system / package-manager bin prefixes omitted from minimal GUI or non-login SSH `PATH`s
pub fn find_termd() -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin", "/usr/bin"];
    #[cfg(not(target_os = "macos"))]
    const FALLBACK_DIRS: &[&str] =
        &["/usr/local/bin", "/usr/bin", "/run/current-system/sw/bin", "/nix/var/nix/profiles/default/bin"];

    let env_bin = std::env::var_os("G3D_TERMD_BIN").filter(|v| !v.is_empty()).map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
    let fallback: Vec<&Path> = FALLBACK_DIRS.iter().map(Path::new).collect();
    find_termd_with(env_bin.as_deref(), exe.as_deref(), path_var.as_deref(), home.as_deref(), &fallback)
}

fn find_termd_with(
    env_bin: Option<&Path>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    home: Option<&Path>,
    fallback_dirs: &[&Path],
) -> Result<PathBuf, String> {
    if let Some(explicit) = env_bin {
        if is_executable_file(explicit) {
            return Ok(explicit.to_path_buf());
        }
        return Err(format!("G3D_TERMD_BIN={} is not an executable file", explicit.display()));
    }
    let mut looked = Vec::new();
    if let Some(dir) = current_exe.and_then(Path::parent) {
        let p = dir.join("g3d-termd");
        if is_executable_file(&p) {
            return Ok(p);
        }
        looked.push(p.display().to_string());
    }
    if let Some(path) = path_var.filter(|p| !p.is_empty()) {
        for dir in std::env::split_paths(path) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let p = dir.join("g3d-termd");
            if is_executable_file(&p) {
                return Ok(p);
            }
        }
        looked.push("$PATH".into());
    }
    if let Some(home) = home {
        for rel in [".local/bin/g3d-termd", ".cargo/bin/g3d-termd"] {
            let p = home.join(rel);
            if is_executable_file(&p) {
                return Ok(p);
            }
            looked.push(p.display().to_string());
        }
    }
    for dir in fallback_dirs {
        let p = dir.join("g3d-termd");
        if is_executable_file(&p) {
            return Ok(p);
        }
        looked.push(p.display().to_string());
    }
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

fn scrub_daemon_env(cmd: &mut Command) {
    cmd.env_remove("G3D_TERMD_SOCKET");
    cmd.env_remove("G3D_TERMD_ID");
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|name| name.starts_with("G3D_RELAY_")) {
            cmd.env_remove(key);
        }
    }
    if std::env::var_os("PATH").is_none_or(|p| p.is_empty()) {
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    }
}

fn resolve_termd_bin(termd: Option<&Path>) -> Result<PathBuf, String> {
    match termd {
        Some(p) => {
            if is_executable_file(p) {
                Ok(p.to_path_buf())
            } else {
                Err(format!("g3d-termd binary {} is not an executable file", p.display()))
            }
        }
        None => find_termd(),
    }
}

fn resolve_target_paths(target: &Target, termd_dir: Option<&Path>) -> Result<(PathBuf, PathBuf), String> {
    let (socket, log) = match (target, termd_dir) {
        (Target::Ns(ns), Some(dir)) => {
            paths::validate_name("namespace", ns)?;
            (dir.join(format!("termd-{ns}.sock")), dir.join(format!("termd-{ns}.log")))
        }
        (Target::Ns(ns), None) => {
            paths::validate_name("namespace", ns)?;
            (paths::socket_path(ns), paths::log_path(ns))
        }
        (Target::Socket(p), _) => (p.clone(), target.log()),
    };
    paths::check_socket_path_len(&socket)?;
    Ok((socket, log))
}

fn spawn_daemon(
    bin: &Path,
    target: &Target,
    extra_args: &[OsString],
    termd_dir: Option<&Path>,
) -> Result<Output, String> {
    let mut cmd = Command::new(bin);
    cmd.args(target.termd_args()).arg("--daemon").args(extra_args);
    scrub_daemon_env(&mut cmd);
    if let Some(dir) = termd_dir {
        cmd.env("G3D_TERMD_DIR", dir);
    }
    cmd.output().map_err(|e| format!("start {}: {e}", bin.display()))
}

fn format_start_failure(socket: &Path, bin: &Path, out: &Output, log: &Path, err: &dyn std::fmt::Display) -> String {
    let started_msg = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let tail = std::fs::read_to_string(log)
        .map(|s| s.lines().rev().take(10).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
        .unwrap_or_default();
    format!(
        "termd did not come up at {} ({err}); {} exited {}{}; log {}:\n{tail}",
        socket.display(),
        bin.display(),
        out.status,
        if started_msg.is_empty() { String::new() } else { format!(": {started_msg}") },
        log.display()
    )
}

/// Starts `g3d-termd <target> --daemon` and, once the spawned `--daemon` launcher exits, waits up
/// to `timeout` for its socket to accept a verified same-UID connection, without attaching a
/// [`Client`].
///
/// Validates the target name and socket path length (`<= MAX_SOCKET_PATH_BYTES`), scrubs caller
/// session/relay variables (`G3D_TERMD_SOCKET`, `G3D_TERMD_ID`, `G3D_RELAY_*`), runs `--daemon` to
/// completion via [`Command::output`] (which detaches immediately on success, matching
/// [`connect_or_start`]; `timeout` bounds the subsequent socket-readiness wait, not the launcher
/// process itself), and polls until the socket is ready. Returns the resolved `g3d-termd` binary
/// path on success.
pub fn start_daemon_only(target: &Target, termd: Option<&Path>, timeout: Duration) -> Result<PathBuf, String> {
    start_daemon_only_with(target, termd, &[], None, timeout)
}

/// Like [`start_daemon_only`], with optional extra daemon CLI arguments and an explicit
/// `G3D_TERMD_DIR` override (avoiding process-wide env mutation).
pub fn start_daemon_only_with(
    target: &Target,
    termd: Option<&Path>,
    extra_args: &[OsString],
    termd_dir: Option<&Path>,
    timeout: Duration,
) -> Result<PathBuf, String> {
    let (socket, log) = resolve_target_paths(target, termd_dir)?;
    let bin = resolve_termd_bin(termd)?;
    // A daemon that lost the race to another starter fails at the lock; the winner serves.
    let out = spawn_daemon(&bin, target, extra_args, termd_dir)?;
    let uid = rustix::process::getuid().as_raw();
    let deadline = Instant::now() + timeout;
    let mut wait = Duration::from_millis(20);
    loop {
        let ready = check_socket_parent(&socket, uid).and_then(|()| {
            let sock = connect_nonblocking(&socket, deadline)?;
            verify_peer_uid(&sock, uid)?;
            Ok(())
        });
        match ready {
            Ok(()) => return Ok(bin),
            Err(e)
                if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
                    && Instant::now() < deadline =>
            {
                let left = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(wait.min(left));
                wait = (wait * 2).min(Duration::from_millis(200));
            }
            Err(e) => return Err(format_start_failure(&socket, &bin, &out, &log, &e)),
        }
    }
}

/// Connects, starting the daemon (`g3d-termd <target> --daemon`) if nothing listens, then
/// retrying for up to 3 s. Fails loud with the daemon log's tail.
pub fn connect_or_start(target: &Target, name: &str, termd: Option<&Path>) -> Result<Client, String> {
    match connect(target, name) {
        Ok(c) => return Ok(c),
        Err(e) if not_running(&e) => {}
        Err(e) => return Err(format!("termd at {}: {e}", target.socket().display())),
    }
    let (socket, log) = resolve_target_paths(target, None)?;
    let bin = resolve_termd_bin(termd)?;
    // A daemon that lost the race to another starter fails at the lock; the winner serves.
    let out = spawn_daemon(&bin, target, &[], None)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut wait = Duration::from_millis(20);
    loop {
        match connect(target, name) {
            Ok(c) => return Ok(c),
            Err(e) if not_running(&e) && Instant::now() < deadline => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(250));
            }
            Err(e) => return Err(format_start_failure(&socket, &bin, &out, &log, &e)),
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

    #[test]
    fn find_termd_with_precedence_and_executable_checks() {
        use std::os::unix::fs::PermissionsExt;

        let base = mkdtemp("g3d-find");
        let make_bin = |rel: &str, mode: u32| -> PathBuf {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };

        // 1. Explicit G3D_TERMD_BIN wins when executable, and fails loud (no fallback) when not.
        let env_exec = make_bin("env/custom-termd", 0o700);
        let env_nonexec = make_bin("env/nonexec-termd", 0o600);
        let sys_dir = base.join("sys");
        let sys_bin = make_bin("sys/g3d-termd", 0o700);
        assert_eq!(find_termd_with(Some(&env_exec), None, None, None, &[sys_dir.as_path()]).unwrap(), env_exec);
        let err = find_termd_with(Some(&env_nonexec), None, None, None, &[sys_dir.as_path()]).unwrap_err();
        assert!(err.contains("G3D_TERMD_BIN"), "{err}");

        // 2. Fallback dir finds executable when earlier locations lack one; non-executable skipped.
        let nonexec_exe_dir = base.join("exe-nonexec");
        let _ = make_bin("exe-nonexec/g3d-termd", 0o600);
        let fake_exe_nonexec = nonexec_exe_dir.join("g3d");
        assert_eq!(find_termd_with(None, Some(&fake_exe_nonexec), None, None, &[sys_dir.as_path()]).unwrap(), sys_bin);

        // 3. HOME/.local/bin beats fallback dir; PATH beats HOME; beside current_exe beats PATH.
        let home = base.join("home");
        let local_bin = make_bin("home/.local/bin/g3d-termd", 0o700);
        assert_eq!(find_termd_with(None, None, None, Some(&home), &[sys_dir.as_path()]).unwrap(), local_bin);

        let path_dir = base.join("path");
        let path_bin = make_bin("path/g3d-termd", 0o700);
        assert_eq!(
            find_termd_with(None, None, Some(path_dir.as_os_str()), Some(&home), &[sys_dir.as_path()]).unwrap(),
            path_bin
        );

        let exe_dir = base.join("exe");
        let exe_bin = make_bin("exe/g3d-termd", 0o700);
        let fake_exe = exe_dir.join("g3d");
        assert_eq!(
            find_termd_with(None, Some(&fake_exe), Some(path_dir.as_os_str()), Some(&home), &[sys_dir.as_path()])
                .unwrap(),
            exe_bin
        );

        // 4. Missing everywhere returns a descriptive error.
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = find_termd_with(None, None, Some(empty.as_os_str()), None, &[empty.as_path()]).unwrap_err();
        assert!(err.contains("no g3d-termd binary"), "{err}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_daemon_only_validates_inputs_and_waits_for_verified_socket() {
        use std::os::unix::net::UnixListener;

        let dir = mkdtemp("g3d-start-only");
        let true_bin = ["/usr/bin/true", "/bin/true"].iter().map(Path::new).find(|p| is_executable_file(p)).unwrap();
        let false_bin = ["/usr/bin/false", "/bin/false"].iter().map(Path::new).find(|p| is_executable_file(p)).unwrap();

        // Rejects invalid namespace before spawning anything.
        let err = start_daemon_only(&Target::Ns("bad/ns".into()), Some(true_bin), Duration::ZERO).unwrap_err();
        assert!(err.contains("must be 1 to 64 bytes"), "{err}");

        // Rejects socket path exceeding MAX_SOCKET_PATH_BYTES before spawning anything.
        let long_sock = PathBuf::from(format!("/{}", "a".repeat(paths::MAX_SOCKET_PATH_BYTES)));
        let err = start_daemon_only(&Target::Socket(long_sock), Some(true_bin), Duration::ZERO).unwrap_err();
        assert!(err.contains("exceeding the 100-byte"), "{err}");

        // Rejects non-existent explicit binary.
        let sock = dir.join("termd-ok.sock");
        let err = start_daemon_only(&Target::Socket(sock.clone()), Some(&dir.join("no-such-bin")), Duration::ZERO)
            .unwrap_err();
        assert!(err.contains("not an executable file"), "{err}");

        // Succeeds immediately without attaching a client when a verified same-UID listener answers.
        let ln = UnixListener::bind(&sock).unwrap();
        let used = start_daemon_only(&Target::Socket(sock.clone()), Some(true_bin), Duration::from_secs(2)).unwrap();
        assert_eq!(used, true_bin);
        drop(ln);

        // Fails loud with log tail when nothing binds the socket within timeout (Duration::ZERO: no sleep).
        let unbound = dir.join("termd-missing.sock");
        let log = PathBuf::from(format!("{}.log", unbound.display()));
        std::fs::write(&log, "fatal: mock daemon failed\n").unwrap();
        let err = start_daemon_only(&Target::Socket(unbound), Some(false_bin), Duration::ZERO).unwrap_err();
        assert!(err.contains("termd did not come up") && err.contains("fatal: mock daemon failed"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
