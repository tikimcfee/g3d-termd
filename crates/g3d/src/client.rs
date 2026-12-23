//! A blocking termd client: handshake, requests matched to replies by `req`, and every
//! other frame kept in order for the caller.

use g3d_wire::frame::{self, ty};
use g3d_wire::{
    Event, Frame, FrameDecoder, Hello, Op, ReplyErr, ReplyHead, Request, TermInfo, TerminalChange,
    TerminalsFollowReply, Welcome, WireError,
};
use rustix::fd::OwnedFd;
use serde::de::DeserializeOwned;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    /// The daemon refused: a failed `REPLY`, or an `ERROR` frame (the connection is over).
    Wire(WireError),
    /// The daemon sent something this client can't read.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "{e}"),
            ClientError::Wire(e) => write!(f, "{e}"),
            ClientError::Protocol(m) => write!(f, "protocol: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

impl ClientError {
    /// The wire error code, when the daemon refused.
    pub fn code(&self) -> Option<&str> {
        match self {
            ClientError::Wire(e) => Some(&e.code),
            _ => None,
        }
    }
}

/// Result of probing a daemon socket with a deadline ([`Client::probe`]). Distinguishes a
/// verified peer's `ERROR brain_failed` or a verified-dir backlog/handshake timeout from unsafe
/// directories, peer UID mismatches, or protocol errors — without relying on bare
/// `io::ErrorKind::TimedOut`.
pub enum Probe {
    /// Connected and completed `WELCOME` with a verified peer.
    Connected(Box<Client>),
    /// Connected to a verified peer, which answered `ERROR brain_failed`.
    BrainFailed(WireError),
    /// Verified socket directory, and either the listener's backlog stayed full across the
    /// deadline or a verified peer did not answer `WELCOME` within the deadline.
    Unanswered(String),
    /// Nothing listens at the socket (`NotFound` / `ConnectionRefused`).
    NotRunning(io::Error),
    /// Any other failure (unsafe socket directory, symlink, peer UID mismatch, protocol error,
    /// unexpected EOF, etc.): must not proceed to rescue signaling.
    Error(ClientError),
}

pub struct Client {
    sock: UnixStream,
    dec: FrameDecoder,
    next_req: u64,
    backlog: VecDeque<Frame>,
    pub welcome: Welcome,
}

/// Opens `dir` with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and verifies via `fstat` on the open
/// descriptor that it is owned by `uid` with mode `0700` (group/other bits zero). Returning the
/// open directory fd allows callers to `openat` sibling files without re-resolving the path.
pub fn open_verified_dir(dir: &Path, uid: u32) -> io::Result<OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    let clean: PathBuf = dir.components().collect();
    let fd = match rustix::fs::open(
        &clean,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("termd socket parent {} is not a real directory", clean.display()),
            ));
        }
        Err(e) => return Err(io::Error::from(e)),
    };
    let m = rustix::fs::fstat(&fd).map_err(io::Error::from)?;
    #[allow(clippy::unnecessary_cast)]
    if (m.st_uid as u32) != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("termd socket directory {} is owned by uid {}, want uid {uid}", clean.display(), m.st_uid),
        ));
    }
    #[allow(clippy::unnecessary_cast)]
    let mode = (m.st_mode as u32) & 0o7777;
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "termd socket directory {} has unsafe mode {:04o} (group/other access must be 0)",
                clean.display(),
                mode
            ),
        ));
    }
    Ok(fd)
}

/// Strict directory verification for `--rescue`: resolves a bare relative socket path's parent to
/// `.` so even `--socket foo.sock` must live in a `0700` directory owned by `uid`, and returns
/// the verified directory fd plus the socket's basename for `openat`.
pub fn open_verified_socket_dir(socket: &Path, uid: u32) -> io::Result<(OwnedFd, OsString)> {
    let name = socket
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid socket path {}", socket.display()))
        })?
        .to_os_string();
    let dir = socket.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let fd = open_verified_dir(dir, uid)?;
    Ok((fd, name))
}

/// Verifies that `path`'s parent directory (if any) is a real `0700` directory owned by `uid`.
pub fn check_socket_parent(path: &Path, uid: u32) -> io::Result<()> {
    let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    let _ = open_verified_dir(dir, uid)?;
    Ok(())
}

enum ConnectErr {
    NotRunning(io::Error),
    BacklogFull,
    Io(io::Error),
}

/// Non-blocking `AF_UNIX` `SOCK_STREAM` connect bounded by `deadline`, so a full listener backlog
/// (where a blocking `connect(2)` on Linux waits indefinitely) times out cleanly instead of
/// hanging forever.
fn connect_nonblocking_raw(path: &Path, deadline: Instant) -> Result<UnixStream, ConnectErr> {
    use rustix::fs::OFlags;
    use rustix::io::{Errno, FdFlags};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
    use std::os::fd::AsRawFd;

    let addr = SocketAddrUnix::new(path).map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
    loop {
        let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)
            .map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
        rustix::io::fcntl_setfd(&fd, FdFlags::CLOEXEC).map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
        rustix::fs::fcntl_setfl(&fd, OFlags::NONBLOCK).map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => {
                rustix::fs::fcntl_setfl(&fd, OFlags::empty()).map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
                return Ok(UnixStream::from(fd));
            }
            Err(e @ (Errno::NOENT | Errno::CONNREFUSED)) => return Err(ConnectErr::NotRunning(io::Error::from(e))),
            Err(Errno::AGAIN) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ConnectErr::BacklogFull);
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
            }
            Err(Errno::INPROGRESS) => {
                let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                let ready = loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(ConnectErr::BacklogFull);
                    }
                    let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
                    // SAFETY: valid single pollfd owned here.
                    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                    if rc < 0 {
                        let e = io::Error::last_os_error();
                        if e.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(ConnectErr::Io(e));
                    }
                    break rc > 0;
                };
                if !ready {
                    return Err(ConnectErr::BacklogFull);
                }
                match rustix::net::sockopt::socket_error(&fd) {
                    Ok(Ok(())) => {
                        rustix::fs::fcntl_setfl(&fd, OFlags::empty())
                            .map_err(|e| ConnectErr::Io(io::Error::from(e)))?;
                        return Ok(UnixStream::from(fd));
                    }
                    Ok(Err(Errno::AGAIN)) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err(ConnectErr::BacklogFull);
                        }
                        std::thread::sleep(left.min(Duration::from_millis(50)));
                    }
                    Ok(Err(e @ (Errno::NOENT | Errno::CONNREFUSED))) => {
                        return Err(ConnectErr::NotRunning(io::Error::from(e)));
                    }
                    Ok(Err(e)) | Err(e) => return Err(ConnectErr::Io(io::Error::from(e))),
                }
            }
            Err(e) => return Err(ConnectErr::Io(io::Error::from(e))),
        }
    }
}

/// Non-blocking `AF_UNIX` `SOCK_STREAM` connect bounded by `deadline`, returning a blocking
/// `UnixStream` on success. Maps a listener backlog that stays full past `deadline` to
/// `io::ErrorKind::TimedOut`.
pub fn connect_nonblocking(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    match connect_nonblocking_raw(path, deadline) {
        Ok(sock) => Ok(sock),
        Err(ConnectErr::NotRunning(e) | ConnectErr::Io(e)) => Err(e),
        Err(ConnectErr::BacklogFull) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("connect to {} timed out (listener backlog full)", path.display()),
        )),
    }
}

/// Queries the kernel peer UID at the other end of a connected Unix stream socket.
pub fn peer_uid(sock: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let cred = rustix::net::sockopt::socket_peercred(sock).map_err(io::Error::from)?;
        Ok(cred.uid.as_raw())
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::os::fd::AsRawFd;
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `sock` is a valid connected Unix stream fd, and `uid`/`gid` are valid out-pointers.
        let rc = unsafe { libc::getpeereid(sock.as_raw_fd(), &mut uid, &mut gid) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }
}

/// Ensures the kernel peer UID on `sock` equals `want_uid`.
pub fn verify_peer_uid(sock: &UnixStream, want_uid: u32) -> io::Result<()> {
    let got = peer_uid(sock)?;
    if got != want_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("termd socket peer is uid {got}, want uid {want_uid}"),
        ));
    }
    Ok(())
}

/// Waits in `poll` until `sock` has something to read or its peer has ended, for at most its read
/// timeout. macOS now and then doesn't wake a reader blocked in `recv` when the peer shuts its end
/// down and keeps the socket open (a stream proxy half-closing), which left the client waiting for
/// good; a reader in `poll` is woken every time.
#[cfg(target_os = "macos")]
fn wait_readable(sock: &UnixStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let deadline = sock.read_timeout()?.map(|t| Instant::now() + t);
    let mut pfd = libc::pollfd { fd: sock.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    loop {
        let ms = match deadline {
            None => -1,
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
            }
        };
        // SAFETY: one valid pollfd, owned here, on an open socket.
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            0 if deadline.is_some_and(|d| Instant::now() >= d) => return Err(io::ErrorKind::WouldBlock.into()),
            0 => {}
            n if n > 0 => return Ok(()),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

impl Client {
    /// Connects and says `HELLO` as `name`, verifying the socket directory and peer UID first.
    pub fn connect(path: &Path, name: &str) -> Result<Self, ClientError> {
        let uid = rustix::process::getuid().as_raw();
        check_socket_parent(path, uid)?;
        let sock = UnixStream::connect(path)?;
        if let Err(e) = verify_peer_uid(&sock, uid) {
            drop(sock);
            return Err(ClientError::Io(e));
        }
        Self::handshake(sock, name)
    }

    /// Adopts an already-connected stream socket file descriptor (`>= 3`) and performs the
    /// `HELLO`/`WELCOME` handshake as `name`.
    ///
    /// The caller owns any transport preamble before `HELLO` (for example a stream proxy's
    /// `{"ok":true}\n` line) and clears `FD_CLOEXEC` before `exec`. This verifies that `fd` is an
    /// open non-listening `SOCK_STREAM` socket, restores `FD_CLOEXEC`, ensures blocking I/O, and
    /// skips local directory and peer-UID checks (the caller already established and authenticated
    /// the connection).
    pub fn from_fd(fd: i32, name: &str) -> Result<Self, ClientError> {
        use rustix::fd::{BorrowedFd, FromRawFd};
        use rustix::io::FdFlags;
        use rustix::net::SocketType;

        if fd < 3 {
            return Err(ClientError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--fd must be >= 3 (got {fd})"),
            )));
        }
        // SAFETY: We only inspect `fd` via `getsockopt`/`fcntl` before taking ownership; on error
        // we return without closing `fd`.
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        match rustix::net::sockopt::socket_type(borrowed) {
            Ok(SocketType::STREAM) => {}
            Ok(other) => {
                return Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("fd {fd} is not a stream socket (type {other:?})"),
                )));
            }
            Err(e) => {
                let io_err = io::Error::from(e);
                return Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("fd {fd} is not a connected stream socket: {io_err}"),
                )));
            }
        }
        #[cfg(not(target_vendor = "apple"))]
        if matches!(rustix::net::sockopt::socket_acceptconn(borrowed), Ok(true)) {
            return Err(ClientError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("fd {fd} is a listening socket, not a connected stream"),
            )));
        }
        rustix::io::fcntl_setfd(borrowed, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        // SAFETY: `fd` is an open non-listening `SOCK_STREAM` descriptor inherited exclusively for
        // this client; transferring ownership to `UnixStream` closes it on drop.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let sock = UnixStream::from(owned);
        sock.set_nonblocking(false)?;
        Self::handshake(sock, name)
    }

    /// Connects and says `HELLO` as `name`, using a non-blocking connect and handshake bounded by
    /// `timeout` (and clearing the socket timeouts once `WELCOME` arrives).
    pub fn connect_timeout(path: &Path, name: &str, timeout: Duration) -> Result<Self, ClientError> {
        match Self::probe(path, name, timeout, false) {
            Probe::Connected(c) => Ok(*c),
            Probe::BrainFailed(e) => Err(ClientError::Wire(e)),
            Probe::Unanswered(why) => Err(ClientError::Io(io::Error::new(io::ErrorKind::TimedOut, why))),
            Probe::NotRunning(e) => Err(ClientError::Io(e)),
            Probe::Error(e) => Err(e),
        }
    }

    /// Probes `path` with a single `timeout` covering both a non-blocking `connect` (so a full
    /// listener backlog cannot hang forever) and the `HELLO`/`WELCOME` handshake.
    ///
    /// When `strict_parent` is true (used by `--rescue`), even a bare relative socket path must
    /// live in a `0700` directory owned by this uid. Only a full backlog on a verified directory
    /// or a handshake timeout after `verify_peer_uid` produces [`Probe::Unanswered`].
    pub fn probe(path: &Path, name: &str, timeout: Duration, strict_parent: bool) -> Probe {
        let uid = rustix::process::getuid().as_raw();
        let dir_check = if strict_parent {
            open_verified_socket_dir(path, uid).map(|_| ())
        } else {
            check_socket_parent(path, uid)
        };
        if let Err(e) = dir_check {
            return if e.kind() == io::ErrorKind::NotFound {
                Probe::NotRunning(e)
            } else {
                Probe::Error(ClientError::Io(e))
            };
        }
        let deadline = Instant::now() + timeout;
        let sock = match connect_nonblocking_raw(path, deadline) {
            Ok(sock) => sock,
            Err(ConnectErr::NotRunning(e)) => return Probe::NotRunning(e),
            Err(ConnectErr::BacklogFull) => {
                return Probe::Unanswered(format!(
                    "listener backlog stayed full for {} s (no brain accepting)",
                    timeout.as_secs()
                ));
            }
            Err(ConnectErr::Io(e)) => return Probe::Error(ClientError::Io(e)),
        };
        if let Err(e) = verify_peer_uid(&sock, uid) {
            drop(sock);
            return Probe::Error(ClientError::Io(e));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Probe::Unanswered(format!("no brain answered within {} s", timeout.as_secs()));
        }
        if let Err(e) = sock.set_read_timeout(Some(left)).and_then(|()| sock.set_write_timeout(Some(left))) {
            return Probe::Error(ClientError::Io(e));
        }
        match Self::handshake(sock, name) {
            Ok(c) => {
                if let Err(e) = c.sock.set_read_timeout(None).and_then(|()| c.sock.set_write_timeout(None)) {
                    return Probe::Error(ClientError::Io(e));
                }
                Probe::Connected(Box::new(c))
            }
            Err(ClientError::Wire(e)) if e.code == g3d_wire::code::BRAIN_FAILED => Probe::BrainFailed(e),
            Err(ClientError::Io(e)) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                Probe::Unanswered(format!("no brain answered within {} s", timeout.as_secs()))
            }
            Err(e) => Probe::Error(e),
        }
    }

    /// Says hello on a connected `sock` and reads the answer. `sock` must be blocking: the client
    /// waits on it for as long as its read timeout, or for good without one.
    pub fn handshake(mut sock: UnixStream, name: &str) -> Result<Self, ClientError> {
        let hello = Hello { proto: g3d_wire::PROTO, client: name.to_owned() };
        // The daemon may answer before reading HELLO (ERROR brain_failed, PROTOCOL.md
        // "Handshake"): a failed write still reads what is waiting, which says why.
        let wrote = sock.write_all(&frame::encode_json(ty::HELLO, 0, &hello));
        let mut c = Client {
            sock,
            dec: FrameDecoder::default(),
            next_req: 1,
            backlog: VecDeque::new(),
            welcome: Welcome {
                proto: [0, 0],
                daemon: String::new(),
                engine: String::new(),
                ns: None,
                pid: None,
                features: Vec::new(),
                max_frame: 0,
                instance: None,
                generation: None,
                holder: None,
                conn: None,
            },
        };
        let f = match (c.read_frame(), wrote) {
            (Ok(f), Ok(())) => f,
            (Err(e @ ClientError::Wire(_)), _) => return Err(e),
            (Err(e), Ok(())) => return Err(e),
            (_, Err(w)) => return Err(ClientError::Io(w)),
        };
        if f.ty != ty::WELCOME {
            return Err(ClientError::Protocol(format!("expected WELCOME, got frame type {:#04x}", f.ty)));
        }
        c.welcome = serde_json::from_slice(&f.payload).map_err(|e| ClientError::Protocol(format!("WELCOME: {e}")))?;
        c.dec.set_max_frame(c.welcome.max_frame as usize);
        Ok(c)
    }

    pub fn stream(&self) -> &UnixStream {
        &self.sock
    }

    /// A second handle on the socket, for a writer on another thread.
    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.sock.try_clone()
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.sock.set_read_timeout(t)
    }

    pub fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.sock.write_all(bytes)
    }

    /// The next frame off the socket (not the backlog). An `ERROR` frame is returned as
    /// `ClientError::Wire`.
    pub fn read_frame(&mut self) -> Result<Frame, ClientError> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match self.dec.next_frame() {
                Ok(Some(f)) => {
                    if f.ty == ty::ERROR {
                        let e: WireError = serde_json::from_slice(&f.payload)
                            .map_err(|e| ClientError::Protocol(format!("ERROR: {e}")))?;
                        return Err(ClientError::Wire(e));
                    }
                    return Ok(f);
                }
                Ok(None) => {}
                Err(e) => return Err(ClientError::Protocol(e.to_string())),
            }
            #[cfg(target_os = "macos")]
            wait_readable(&self.sock).map_err(ClientError::Io)?;
            let n = match self.sock.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ClientError::Io(e)),
            };
            if n == 0 {
                return Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the connection",
                )));
            }
            self.dec.feed(&buf[..n]);
        }
    }

    /// The next frame: what a request set aside first, then the socket.
    pub fn next_frame(&mut self) -> Result<Frame, ClientError> {
        match self.backlog.pop_front() {
            Some(f) => Ok(f),
            None => self.read_frame(),
        }
    }

    /// Sends a request without waiting; returns its `req`. A request larger than the daemon's
    /// `max_frame` is refused here (`too_large`) and never sent: the daemon would end the whole
    /// connection over it.
    pub fn send_request(&mut self, op: Op) -> Result<u64, ClientError> {
        let req = self.next_req;
        let bytes = frame::encode_json(ty::REQUEST, 0, &Request { req, op });
        let len = bytes.len() - frame::HEADER_LEN;
        let max = self.welcome.max_frame as usize;
        if max > 0 && len > max {
            return Err(ClientError::Wire(WireError::new(
                g3d_wire::code::TOO_LARGE,
                format!("the request is {len} B as JSON; the daemon takes at most {max} B (max_frame)"),
            )));
        }
        self.next_req += 1;
        self.sock.write_all(&bytes)?;
        Ok(req)
    }

    /// Sends a request and waits for its reply; frames that arrive first are kept for
    /// `next_frame`. Returns the reply's JSON payload.
    pub fn request_raw(&mut self, op: Op) -> Result<Vec<u8>, ClientError> {
        let req = self.send_request(op)?;
        loop {
            let f = self.read_frame()?;
            if f.ty == ty::REPLY {
                let head: ReplyHead =
                    serde_json::from_slice(&f.payload).map_err(|e| ClientError::Protocol(format!("REPLY: {e}")))?;
                if head.req == req {
                    if !head.ok {
                        let e: ReplyErr = serde_json::from_slice(&f.payload)
                            .map_err(|e| ClientError::Protocol(format!("REPLY error: {e}")))?;
                        return Err(ClientError::Wire(e.error));
                    }
                    return Ok(f.payload);
                }
            }
            self.backlog.push_back(f);
        }
    }

    pub fn request<T: DeserializeOwned>(&mut self, op: Op) -> Result<T, ClientError> {
        let payload = self.request_raw(op)?;
        serde_json::from_slice(&payload).map_err(|e| ClientError::Protocol(format!("reply body: {e}")))
    }

    /// The frames requests have set aside so far, without reading the socket.
    pub fn take_backlog(&mut self) -> Vec<Frame> {
        self.backlog.drain(..).collect()
    }

    /// Sends `INPUT` for `handle`.
    pub fn input(&mut self, handle: u32, bytes: &[u8]) -> io::Result<()> {
        self.sock.write_all(&frame::encode(ty::INPUT, handle, bytes))
    }

    /// (1.14; renamed from `credit` in 1.16) Sends `FRAME_ACK` for `handle`, acknowledging `count`
    /// screen frames (`count >= 1`) to free slots in its in-flight sliding window.
    pub fn frame_ack(&mut self, handle: u32, count: u16) -> io::Result<()> {
        debug_assert!(count >= 1, "FRAME_ACK count must be >= 1");
        self.sock.write_all(&frame::encode_frame_ack(handle, count))
    }

    /// (1.8) Follows the set of terminals (PROTOCOL.md "`terminals_follow`"): returns the set now;
    /// from that moment every change comes as a [`SetEvent`], read with
    /// [`next_set_event`](Self::next_set_event). Again after a [`SetEvent::Lagged`], for a fresh
    /// set. A daemon without the feature `terminals_follow` (before 1.8) answers `unknown_op`.
    pub fn terminals_follow(&mut self) -> Result<Vec<TermInfo>, ClientError> {
        let set = self.request::<TerminalsFollowReply>(Op::TerminalsFollow)?.terminals;
        // Changes an earlier follow sent before this reply are in the set already: told again
        // after it, a `created` would read as a second terminal. The namespace's end stays: it is
        // news whenever it came (a follow as the namespace leaves gets it after the reply anyway).
        self.backlog.retain(|f| !matches!(SetEvent::from_frame(f), Ok(Some(SetEvent::Change(_) | SetEvent::Lagged))));
        Ok(set)
    }

    /// (1.8) Stops following the set. Events already on their way may still come.
    pub fn terminals_unfollow(&mut self) -> Result<(), ClientError> {
        self.request::<g3d_wire::Empty>(Op::TerminalsUnfollow).map(|_| ())
    }

    /// (1.8) The next change to the set, after [`terminals_follow`](Self::terminals_follow). Every
    /// other frame is skipped: this is for a connection that only follows (a connection that also
    /// subscribes reads its frames with [`next_frame`](Self::next_frame) and picks these out with
    /// [`SetEvent::from_frame`]). After [`SetEvent::Leaving`] the daemon closes the connection; an
    /// end without it (`ClientError::Io`, or `ClientError::Wire` with code `restart`) is a
    /// restart: reconnect and follow again (PROTOCOL.md "Restarts").
    pub fn next_set_event(&mut self) -> Result<SetEvent, ClientError> {
        loop {
            let f = self.next_frame()?;
            if let Some(ev) = SetEvent::from_frame(&f)? {
                return Ok(ev);
            }
        }
    }
}

/// (1.8) What a `terminals_follow`er hears on stream 0 (PROTOCOL.md "`terminals_follow`").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetEvent {
    /// A terminal was created, its program exited, it closed, or (1.13) its label changed.
    Change(TerminalChange),
    /// This follower fell behind past the daemon's bound: no more changes come until it follows
    /// again, which answers a fresh set.
    Lagged,
    /// The namespace is leaving on purpose (`exit_reason`: `stop`, `sigterm`, `idle`, or a word a
    /// later daemon adds); every terminal is closed and the connection closes next.
    Leaving { exit_reason: Option<String> },
}

impl SetEvent {
    /// The event `f` carries, if it is one of these; `None` for every other frame.
    pub fn from_frame(f: &Frame) -> Result<Option<SetEvent>, ClientError> {
        if f.ty != ty::EVENT || f.stream != 0 {
            return Ok(None);
        }
        // Only `ev` first: another stream-0 event (a status document) is skipped without being
        // decoded, so a part of it this client can't read never ends a follower's reading.
        #[derive(serde::Deserialize)]
        struct Ev {
            ev: String,
        }
        let Ev { ev } = serde_json::from_slice(&f.payload).map_err(|e| ClientError::Protocol(format!("EVENT: {e}")))?;
        if !matches!(ev.as_str(), "terminal" | "terminals_lagged" | "namespace") {
            return Ok(None);
        }
        let ev: Event =
            serde_json::from_slice(&f.payload).map_err(|e| ClientError::Protocol(format!("EVENT {ev}: {e}")))?;
        Ok(match ev {
            Event::Terminal(TerminalChange::Unknown) => None,
            Event::Terminal(c) => Some(SetEvent::Change(c)),
            Event::TerminalsLagged => Some(SetEvent::Lagged),
            Event::Namespace { exit_reason, .. } => Some(SetEvent::Leaving { exit_reason }),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    fn short_tmp_dir(tag: &str) -> PathBuf {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let tmpl = CString::new(format!("/tmp/g3d-cli-{tag}-XXXXXX")).unwrap();
        let mut buf = tmpl.into_bytes_with_nul();
        // SAFETY: mutable NUL-terminated mkdtemp template.
        let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
        assert!(!ptr.is_null(), "mkdtemp failed: {}", io::Error::last_os_error());
        buf.pop();
        PathBuf::from(std::ffi::OsStr::from_bytes(&buf))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_times_out_cleanly_on_full_unix_listener_backlog() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
        let dir = short_tmp_dir("backlog");
        let sock_path = dir.join("termd-full.sock");
        let ln = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        let addr = SocketAddrUnix::new(&sock_path).unwrap();
        rustix::net::bind(&ln, &addr).unwrap();
        rustix::net::listen(&ln, 1).unwrap();

        // Fill the listener's backlog (without ever accepting) until non-blocking connect hits EAGAIN.
        let mut fillers = Vec::new();
        for _ in 0..64 {
            let c = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
            rustix::fs::fcntl_setfl(&c, rustix::fs::OFlags::NONBLOCK).unwrap();
            match rustix::net::connect(&c, &addr) {
                Ok(()) => fillers.push(c),
                Err(rustix::io::Errno::AGAIN) => break,
                Err(e) => panic!("unexpected connect error while filling backlog: {e}"),
            }
        }
        assert!(!fillers.is_empty(), "expected at least one queued connection");

        let at = Instant::now();
        match Client::probe(&sock_path, "test", Duration::from_millis(200), true) {
            Probe::Unanswered(why) => {
                assert!(why.contains("backlog"), "expected backlog reason, got: {why}");
            }
            Probe::Connected(_) => panic!("unexpected Connected"),
            Probe::BrainFailed(e) => panic!("unexpected BrainFailed: {e}"),
            Probe::NotRunning(e) => panic!("unexpected NotRunning: {e}"),
            Probe::Error(e) => panic!("unexpected Error: {e}"),
        }
        assert!(at.elapsed() < Duration::from_secs(3), "probe hung for {:?}", at.elapsed());

        drop(fillers);
        drop(ln);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_rejects_0755_and_symlink_socket_dirs_and_verifies_peer_uid() {
        let dir755 = short_tmp_dir("755");
        std::fs::set_permissions(&dir755, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock755 = dir755.join("termd-test.sock");
        let _ln755 = UnixListener::bind(&sock755).unwrap();
        match Client::connect(&sock755, "test") {
            Err(ClientError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}"),
            other => panic!("expected PermissionDenied on 0755 dir, got {}", other.err().unwrap()),
        }
        let _ = std::fs::remove_dir_all(&dir755);

        let real = short_tmp_dir("real");
        let link_parent = short_tmp_dir("lnk");
        let link = link_parent.join("sym");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real_sock = real.join("termd-ok.sock");
        let ln = UnixListener::bind(&real_sock).unwrap();

        match Client::connect(&link.join("termd-ok.sock"), "test") {
            Err(ClientError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}"),
            other => panic!("expected PermissionDenied on symlink dir, got {}", other.err().unwrap()),
        }

        // Missing socket directory yields NotFound so connect_or_start knows no daemon runs yet.
        let missing = real.join("nonexistent-subdir").join("termd-none.sock");
        match Client::connect(&missing, "test") {
            Err(ClientError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}"),
            other => panic!("expected NotFound on missing dir, got {}", other.err().unwrap()),
        }

        // Valid 0700 dir + same-UID peer succeeds; verify_peer_uid rejects mismatched UID.
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = ln.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 1024];
            loop {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF before HELLO");
                dec.feed(&buf[..n]);
                if let Some(f) = dec.next_frame().unwrap() {
                    assert_eq!(f.ty, ty::HELLO);
                    tx.send(true).unwrap();
                    break;
                }
            }
            let welcome = Welcome {
                proto: g3d_wire::PROTO,
                daemon: "g3d-termd/test".into(),
                engine: "mock".into(),
                ns: Some("ok".into()),
                pid: Some(std::process::id()),
                features: vec![],
                max_frame: 16 << 20,
                instance: Some("inst-1".into()),
                generation: Some(1),
                holder: None,
                conn: None,
            };
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome)).unwrap();
        });

        let c = Client::connect(&real_sock, "test").unwrap();
        assert_eq!(c.welcome.daemon, "g3d-termd/test");
        assert!(rx.recv().unwrap());
        let uid = rustix::process::getuid().as_raw();
        verify_peer_uid(c.stream(), uid).unwrap();
        let mismatch = verify_peer_uid(c.stream(), uid.wrapping_add(1)).unwrap_err();
        assert_eq!(mismatch.kind(), io::ErrorKind::PermissionDenied);
        drop(c);
        handle.join().unwrap();

        let _ = std::fs::remove_dir_all(&real);
        let _ = std::fs::remove_dir_all(&link_parent);
    }

    #[test]
    fn from_fd_rejects_stdio_and_adopts_stream_with_cloexec() {
        use std::os::fd::IntoRawFd;

        for bad in [-1, 0, 1, 2] {
            match Client::from_fd(bad, "test") {
                Err(ClientError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "fd {bad}: {e}"),
                other => panic!("expected InvalidInput for fd {bad}, got {:?}", other.err()),
            }
        }

        let (client_sock, mut srv) = UnixStream::pair().unwrap();
        // Start without FD_CLOEXEC and nonblocking to prove from_fd restores both.
        rustix::io::fcntl_setfd(&client_sock, rustix::io::FdFlags::empty()).unwrap();
        client_sock.set_nonblocking(true).unwrap();

        let t = std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 1024];
            loop {
                let n = srv.read(&mut buf).unwrap();
                assert!(n > 0);
                dec.feed(&buf[..n]);
                if let Some(f) = dec.next_frame().unwrap() {
                    assert_eq!(f.ty, ty::HELLO);
                    break;
                }
            }
            let welcome = Welcome {
                proto: g3d_wire::PROTO,
                daemon: "g3d-termd/fd-unit".into(),
                engine: "mock".into(),
                ns: None,
                pid: Some(1),
                features: vec![],
                max_frame: 16 << 20,
                instance: Some("inst-fd".into()),
                generation: Some(1),
                holder: None,
                conn: Some(1),
            };
            srv.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome)).unwrap();
        });

        let raw = client_sock.into_raw_fd();
        let c = Client::from_fd(raw, "test").unwrap();
        assert_eq!(c.welcome.daemon, "g3d-termd/fd-unit");
        let flags = rustix::io::fcntl_getfd(c.stream()).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC), "from_fd must set FD_CLOEXEC");
        drop(c);
        t.join().unwrap();
    }

    #[test]
    fn exported_dir_connect_and_peer_uid_primitives_work() {
        let dir = short_tmp_dir("prim");
        let uid = rustix::process::getuid().as_raw();

        // open_verified_dir accepts a private 0700 dir owned by uid and rejects wrong uid.
        let _dirfd = open_verified_dir(&dir, uid).unwrap();
        assert_eq!(open_verified_dir(&dir, uid.wrapping_add(1)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        let sock_path = dir.join("termd-prim.sock");
        check_socket_parent(&sock_path, uid).unwrap();

        // Missing socket yields NotFound immediately without waiting for the deadline.
        let missing = connect_nonblocking(&sock_path, Instant::now() + Duration::from_secs(2)).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let ln = UnixListener::bind(&sock_path).unwrap();
        let sock = connect_nonblocking(&sock_path, Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!(peer_uid(&sock).unwrap(), uid);
        verify_peer_uid(&sock, uid).unwrap();
        assert_eq!(verify_peer_uid(&sock, uid.wrapping_add(1)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        drop(sock);
        drop(ln);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
