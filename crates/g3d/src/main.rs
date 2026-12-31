//! g3d: the reference termd client. Attach to a terminal from any real terminal, watch
//! one, list, create, kill, stop (docs/DESIGN.md, "`g3d`: attach from any terminal").
//!
//!   g3d [--ns NS | --socket PATH | --fd FD] ls
//!   g3d new <id> [--cols N --rows N] [--cwd DIR] [--clean] [--label L] [-e NAME[=VALUE]]... [-- cmd...]
//!   g3d rename [<id>] <label> | g3d rename [<id>] --clear   (no id: this terminal, $G3D_TERMD_ID)
//!   g3d env <id> [--json]
//!   g3d attach <id> [--take [--restore] [--if-vacant]] [--detach-key ^\]
//!   g3d watch <id>
//!   g3d capture <id> [--history N] [--vt | --grid]
//!   g3d send <id> [text]          (stdin when no text)
//!   g3d key [--option-as-alt auto|true|false] <id> <chord>...   (shift+enter, ctrl+c, alt+left)
//!   g3d paste <id> [text] [--unsafe]   (stdin when no text)
//!   g3d kill <id> [--signal HUP|TERM|KILL]
//!   g3d upgrade [--all] [--binary PATH] [--holder [--rescue]]
//!   g3d status [--json] [--follow [--interval MS]]
//!   g3d capabilities [--json]
//!   g3d stop

#![allow(unknown_lints, clippy::large_unopt_stack_frames)]

use clap::{Parser, Subcommand};
use g3d::client::{Client, ClientError, Probe};
use g3d::start::{self, Reconnect, Target};
use g3d::{ClientCapabilities, EXIT_RECONNECT, EXIT_RECONNECT_PRE_LIVE};
use g3d_wire::frame::{self, ty};
use g3d_wire::*;
use rustix::termios::{self, OptionalActions, Termios};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "g3d", version = g3d::DISPLAY_VERSION, about = "Attach to, watch and manage g3d-termd terminals")]
struct Cli {
    /// The daemon's namespace (default: the daemon of the terminal this runs in, by
    /// $G3D_TERMD_SOCKET, else "default").
    #[arg(long, global = true)]
    ns: Option<String>,
    /// An explicit daemon socket instead of a namespace's.
    #[arg(long, global = true, conflicts_with = "ns")]
    socket: Option<PathBuf>,
    /// An already-connected stream socket fd (>= 3) handed in by a caller (after consuming any
    /// transport preamble). Starts directly at HELLO, ignores $G3D_TERMD_SOCKET, and exits 75
    /// (lost after Live) or 76 (failed before Live) on ERROR restart or stream EOF so the caller
    /// may reconnect.
    #[arg(long, global = true, value_parser = clap::value_parser!(i32).range(3..), conflicts_with_all = ["ns", "socket"])]
    fd: Option<i32>,
    /// attach, watch and status --follow ride a restart of termd's engine (a crash, an upgrade)
    /// for up to this many seconds before giving up.
    #[arg(long, global = true, default_value_t = start::RECONNECT_WINDOW.as_secs(), env = "G3D_RECONNECT_WINDOW")]
    reconnect_window: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the terminals.
    Ls,
    /// Start a program on a new terminal (starts the daemon if needed).
    New {
        id: String,
        #[arg(long, default_value_t = 80)]
        cols: u16,
        #[arg(long, default_value_t = 24)]
        rows: u16,
        /// Where it starts (default: this directory, as `tmux new` does).
        #[arg(long)]
        cwd: Option<String>,
        /// Send none of this shell's environment: the terminal starts from the desktop session's,
        /// as one the wall opens does (default: this shell's environment is the base, as a
        /// multiplexer's new session's is).
        #[arg(long)]
        clean: bool,
        /// NAME=VALUE sets a variable; NAME alone passes this shell's NAME (or removes it when
        /// this shell has none). Repeatable; wins over everything but termd's own.
        #[arg(short = 'e', long = "env", value_name = "NAME[=VALUE]")]
        env: Vec<String>,
        /// Its label from the start: the name every client shows beside its id (protocol 1.13).
        #[arg(long)]
        label: Option<String>,
        /// The program and its arguments (default: the account's shell, as a login shell).
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// A terminal's environment as its program started with it, each variable with its source
    /// (caller, session, fill, file, request or termd).
    Env {
        id: String,
        /// The reply as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Attach this terminal: see the screen, type into it.
    #[command(
        after_help = "Exit codes:\n  0    detached cleanly (Ctrl-\\ Ctrl-\\, EOF, SIGTERM, or SIGHUP; on 1.9 --restore, an unconfirmed detach still exits 0 because EOF restores), terminal exited, or namespace left (exiting)\n  1    connection, daemon, or I/O error; or 1.8 --take --restore fallback resize failed or was not confirmed (2nd chord, stdin EOF, 2nd SIGTERM, SIGHUP, or connection drop before reply)\n  2    invalid command-line arguments (or option unsupported by an older daemon)\n  3    ownership demotion (--take: another client took the terminal)\n  4    already owned (--take --if-vacant: another client owns the terminal)\n  75   connection lost after reaching Live (--fd: ERROR restart or stream EOF after WELCOME and subscribe; the caller may reconnect)\n  76   connection failed before reaching Live (--fd: ERROR restart or stream EOF during HELLO, pre-subscribe list, or subscribe; the caller may reconnect)\n  101  internal panic (tty restored)"
    )]
    Attach {
        id: String,
        /// Own the size: this window's size becomes the terminal's, for every viewer.
        /// Ends with exit code 3 when another client takes the terminal (attach again to take it back).
        #[arg(long)]
        take: bool,
        /// With --take: take a transient lease (protocol 1.9) that restores the previous size and
        /// prior owner on detach or disconnect. Against a 1.8 daemon, remembers the size and
        /// resizes back on clean detach only.
        #[arg(long, requires = "take")]
        restore: bool,
        /// With --take: refuse (exit 4) without resizing if another client already owns the
        /// terminal (requires protocol 1.9).
        #[arg(long, requires = "take")]
        if_vacant: bool,
        /// The key pressed twice to detach, as ^X (some keyboard layouts need another).
        #[arg(long, default_value = "^\\", env = "G3D_DETACH_KEY")]
        detach_key: String,
    },
    /// Watch a terminal without typing into it.
    #[command(
        after_help = "Exit codes:\n  0    stopped watching (Ctrl-C, Ctrl-\\ Ctrl-\\, EOF, SIGTERM, or SIGHUP), terminal exited, or namespace left (exiting)\n  1    connection, daemon, or I/O error\n  2    invalid command-line arguments\n  75   connection lost after reaching Live (--fd: ERROR restart or stream EOF after WELCOME and subscribe; the caller may reconnect)\n  76   connection failed before reaching Live (--fd: ERROR restart or stream EOF during HELLO or subscribe; the caller may reconnect)\n  101  internal panic (tty restored)"
    )]
    Watch {
        id: String,
        #[arg(long, default_value = "^\\", env = "G3D_DETACH_KEY")]
        detach_key: String,
    },
    /// Print the screen (and some scrollback) as text.
    Capture {
        id: String,
        #[arg(long, default_value_t = 0)]
        history: u32,
        /// Keep colours and styles (SGR).
        #[arg(long, conflicts_with = "grid")]
        vt: bool,
        /// The cells as JSON: rows of style runs (protocol 1.7's `"grid"`).
        #[arg(long)]
        grid: bool,
    },
    /// Type bytes into a terminal exactly as given (stdin when no text), as tmux send-keys -l
    /// does: no encoding, no bracketing.
    Send { id: String, text: Option<String> },
    /// Press keys in a terminal, each a chord (shift+enter, ctrl+c, alt+left, F5, a): termd
    /// encodes them as the program asked to read keys (Kitty keyboard, modifyOtherKeys, cursor
    /// key modes), as a terminal's keyboard would.
    Key {
        /// Whether Alt is Alt when it made a character (macOS Option): auto (Alt unless it typed
        /// one), true, false (Ghostty's `macos-option-as-alt`, per key event; protocol 1.3).
        #[arg(long, default_value = "auto")]
        option_as_alt: OptionAsAlt,
        id: String,
        #[arg(required = true)]
        chords: Vec<String>,
    },
    /// A pointer event in a terminal: termd encodes it as the program asked to hear the mouse
    /// (X10, normal, button-event or any-event tracking; the default, UTF-8, SGR, urxvt or
    /// SGR-pixels format), as a terminal's mouse reporting would (protocol 1.4). Says so when the
    /// program didn't ask to hear it.
    Mouse {
        id: String,
        /// press, release or move.
        #[arg(value_parser = parse_mouse_action)]
        action: MouseAction,
        /// left, middle, right, none (a move with no button), wheel-up, wheel-down, wheel-left,
        /// wheel-right, or 8..11.
        button: MouseButton,
        /// Cells from the left edge, from 0 (3.5: the middle of the fourth column).
        col: f64,
        /// Cells from the top, from 0.
        row: f64,
        /// Modifiers held, W3C names: Shift, Control, Alt, Meta (comma-separated).
        #[arg(long, value_delimiter = ',')]
        mods: Vec<String>,
    },
    /// Paste text into a terminal (stdin when no text): bracketed when the program asked for
    /// bracketed paste, refused when it could run commands (Ghostty's paste protection).
    Paste {
        id: String,
        text: Option<String>,
        /// Paste even text that could run commands: a line break the program would read as Enter,
        /// or the bracketed-paste end.
        #[arg(long = "unsafe")]
        allow_unsafe: bool,
        /// Send the text in chunks of at most this many bytes (one paste, streamed: each chunk
        /// waits for the program to have room, as a terminal's paste does). Capped so a chunk of
        /// control characters still fits the daemon's max_frame as JSON.
        #[arg(long, default_value_t = g3d_wire::paste::PASTE_CHUNK_MAX)]
        chunk: usize,
    },
    /// Set a terminal's label: the name every client shows beside its id, which never changes
    /// (protocol 1.13). With the label alone, inside a termd terminal, labels that terminal
    /// ($G3D_TERMD_ID on its own daemon), so an agent can name itself.
    Rename {
        /// [ID] LABEL, or with --clear [ID]. termd strips control and bidi characters, trims, and
        /// keeps at most 128 bytes; it prints the label as kept.
        #[arg(value_name = "ID_OR_LABEL", num_args = 0..=2)]
        args: Vec<String>,
        /// Clear the label.
        #[arg(long)]
        clear: bool,
    },
    /// Kill a terminal's program.
    Kill {
        id: String,
        #[arg(long)]
        signal: Option<String>,
    },
    /// Kill every terminal and stop the daemon.
    Stop,
    /// The daemon, its terminals and recent errors: one document from the daemon, rendered.
    #[command(
        after_help = "Exit codes:\n  0    completed, or (with --follow) namespace left (exiting)\n  1    connection, daemon, or I/O error\n  2    invalid command-line arguments\n  75   connection lost after reaching Live (--fd --follow: ERROR restart or stream EOF after WELCOME and status_follow; the caller may reconnect)\n  76   connection failed before reaching Live (--fd: ERROR restart or stream EOF during HELLO, status, or status_follow; the caller may reconnect)"
    )]
    Status {
        /// The document as JSON (with --follow: one per line).
        #[arg(long)]
        json: bool,
        /// Keep rendering it as the daemon pushes changes; rides a restart of its engine.
        #[arg(long)]
        follow: bool,
        /// With --follow: the least time between two documents, in ms (the daemon clamps it).
        #[arg(long)]
        interval: Option<u64>,
    },
    /// Print this g3d binary's client capabilities and build revision (no daemon or tty contact).
    Capabilities {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Replace the daemon's engine (its brain) without ending any terminal. With the brain
    /// failed, retries it now (SIGHUP to the holder).
    Upgrade {
        /// Upgrade every daemon whose socket lives in the default socket directory
        /// (`$G3D_TERMD_DIR`, `/run/user/<uid>/g3d`, or `/tmp/g3d-<uid>`).
        #[arg(long, conflicts_with_all = ["ns", "socket", "fd", "rescue"])]
        all: bool,
        /// The new g3d-termd (default: the path the daemon was started from).
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Replace the holder too, in place (the same pid: every shell stays its child), and the
        /// brain with it: for a holder fix or a new hold protocol.
        #[arg(long)]
        holder: bool,
        /// Re-exec a holder whose brain is not serving into the binary on disk (SIGUSR1),
        /// keeping every terminal. Refused while a brain is serving or if the holder does not
        /// advertise rescue support. Terminals restore from their saved screens.
        #[arg(long, requires = "holder", conflicts_with = "binary")]
        rescue: bool,
    },
}

/// Where `g3d` connects: either a dialable namespace/socket target, or a pre-connected `--fd`.
#[derive(Clone)]
enum Source {
    Target(Target),
    Fd(i32),
}

impl Source {
    fn label(&self) -> String {
        match self {
            Source::Target(t) => t.socket().display().to_string(),
            Source::Fd(fd) => format!("fd {fd}"),
        }
    }
}

/// Whether a `--fd` session has reached Live (`WELCOME` + `subscribe`/`status_follow` ok).
#[derive(Clone, Copy)]
enum FdPhase {
    PreLive,
    Live,
}

fn is_reconnectable_err(e: &ClientError) -> bool {
    match e {
        ClientError::Wire(w) => w.code == code::RESTART,
        ClientError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
        ),
        _ => false,
    }
}

fn exit_fd_err(fd: i32, e: &ClientError, exiting_ok: bool, quiet: bool, phase: FdPhase) -> ! {
    if exiting_ok && e.code() == Some(code::EXITING) {
        if !quiet {
            eprintln!("g3d: {e}");
        }
        std::process::exit(0);
    }
    if is_reconnectable_err(e) {
        if !quiet {
            eprintln!("g3d: fd {fd}: {e} (connection lost; the caller may reconnect)");
        }
        let code = match phase {
            FdPhase::Live => EXIT_RECONNECT,
            FdPhase::PreLive => EXIT_RECONNECT_PRE_LIVE,
        };
        std::process::exit(code);
    }
    die(format!("fd {fd}: {e}"))
}

fn req_err(src: &Source, e: ClientError) -> ! {
    match src {
        Source::Fd(fd) => exit_fd_err(*fd, &e, false, false, FdPhase::PreLive),
        Source::Target(_) => die(e),
    }
}

/// A command line `clap` accepted but that doesn't add up: the message, and exit 2 as clap's own.
fn usage(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2);
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("g3d: {msg}");
    std::process::exit(1);
}

fn connect(target: &Target) -> Client {
    start::connect(target, "g3d").unwrap_or_else(|e| match &e {
        ClientError::Io(io)
            if matches!(io.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) =>
        {
            die(format!("no daemon at {} (g3d new <id> starts one)", target.socket().display()))
        }
        _ => die(format!("{}: {e}", target.socket().display())),
    })
}

fn connect_source(src: &Source, exiting_ok: bool, quiet: bool) -> Client {
    match src {
        Source::Target(target) => connect(target),
        Source::Fd(fd) => {
            Client::from_fd(*fd, "g3d").unwrap_or_else(|e| exit_fd_err(*fd, &e, exiting_ok, quiet, FdPhase::PreLive))
        }
    }
}

fn main() {
    let cli = Cli::parse();
    if let Cmd::Capabilities { json } = cli.cmd {
        let caps = ClientCapabilities::current();
        if json {
            println!("{}", serde_json::to_string(&caps).expect("capabilities serialize"));
        } else {
            for cap in &caps.capabilities {
                println!("{cap}");
            }
        }
        return;
    }
    if let Cmd::Upgrade { all: true, binary, holder, rescue: _ } = cli.cmd {
        if let Err(msg) = validate_upgrade_all_args(cli.ns.is_some(), cli.socket.is_some(), cli.fd.is_some()) {
            usage(msg);
        }
        upgrade_all(binary, holder);
        return;
    }
    let window = Duration::from_secs(cli.reconnect_window);
    // This terminal's own id, when `g3d` runs inside a termd terminal and talks to its daemon.
    let mut own_id = None;
    let src = if let Some(fd) = cli.fd {
        Source::Fd(fd)
    } else {
        // Inside a termd terminal, its own daemon, as tmux's client finds its server through $TMUX.
        let inside = std::env::var_os("G3D_TERMD_SOCKET").filter(|v| !v.is_empty()).map(PathBuf::from);
        let target = match (cli.socket, cli.ns, inside) {
            (Some(p), _, _) => Target::Socket(p),
            (None, Some(ns), _) => {
                g3d::paths::validate_name("namespace", &ns).unwrap_or_else(|m| die(m));
                Target::Ns(ns)
            }
            (None, None, Some(p)) => {
                own_id = std::env::var("G3D_TERMD_ID").ok().filter(|v| !v.is_empty());
                Target::Socket(p)
            }
            (None, None, None) => Target::Ns(g3d::paths::DEFAULT_NS.to_owned()),
        };
        Source::Target(target)
    };
    match cli.cmd {
        Cmd::Ls => {
            let mut c = connect_source(&src, false, false);
            let l: ListReply = c.request(Op::List).unwrap_or_else(|e| req_err(&src, e));
            if l.terminals.is_empty() {
                println!("no terminals ({})", src.label());
            }
            for t in l.terminals {
                let s = t.subscribers;
                println!(
                    "{:<16} {:>4}x{:<4} pid {:<8} {}{} [own {} attach {} watch {}] {}",
                    g3d::render::name(&t.id, &t.label),
                    t.cols,
                    t.rows,
                    t.pid,
                    if t.alt { "alt " } else { "" },
                    t.argv.join(" "),
                    s.own,
                    s.attach,
                    s.watch,
                    t.title
                );
            }
        }
        Cmd::New { id, cols, rows, cwd, clean, env, label, argv } => {
            let env = g3d::env::request_env(&env, |k| std::env::var_os(k)).unwrap_or_else(|e| die(e));
            let env_base = if clean {
                None
            } else {
                let (base, skipped) = g3d::env::caller_env(std::env::vars_os());
                if !skipped.is_empty() {
                    eprintln!(
                        "g3d: not sent (the protocol carries [A-Za-z_][A-Za-z0-9_]* names and UTF-8 values): {}",
                        skipped.join(" ")
                    );
                }
                Some(base)
            };
            let mut c = match &src {
                Source::Target(target) => start::connect_or_start(target, "g3d", None).unwrap_or_else(|e| die(e)),
                Source::Fd(_) => connect_source(&src, false, false),
            };
            if label.is_some() && !has_feature(&c, "label") {
                die(format!("{} has no `label` (protocol 1.13); upgrade it (g3d upgrade)", c.welcome.daemon));
            }
            let cwd = cwd.or_else(|| std::env::current_dir().ok().map(|d| d.display().to_string()));
            let r: CreateReply = c
                .request(Op::Create(Create {
                    id,
                    argv: if argv.is_empty() { None } else { Some(argv) },
                    cols,
                    rows,
                    cwd,
                    env: if env.is_empty() { None } else { Some(env) },
                    env_base,
                    label,
                    ..Default::default()
                }))
                .unwrap_or_else(|e| req_err(&src, e));
            println!(
                "{} handle {} pid {} {}x{}: {}{} in {}",
                r.id,
                r.handle,
                r.pid,
                r.cols,
                r.rows,
                r.argv.join(" "),
                if r.login { " (login shell)" } else { "" },
                r.cwd
            );
        }
        Cmd::Env { id, json } => {
            let mut c = connect_source(&src, false, false);
            let raw = c.request_raw(Op::Env(EnvQuery { id: id.clone() })).unwrap_or_else(|e| req_err(&src, e));
            if json {
                println!("{}", String::from_utf8_lossy(&raw));
                return;
            }
            let r: EnvReply = serde_json::from_slice(&raw).unwrap_or_else(|e| die(format!("env: {e}")));
            if r.env.is_empty() {
                println!("{id}: no record of its environment (started under an older termd)");
            }
            print!("{}", g3d::env::render(&r.env));
        }
        Cmd::Capture { id, history, grid: true, .. } => {
            let mut c = connect_source(&src, false, false);
            if !c.welcome.features.iter().any(|f| f == "capture_grid") {
                die(format!("{} has no `capture_grid` (protocol 1.7); upgrade it (g3d upgrade)", c.welcome.daemon));
            }
            let r: CaptureGridReply = c
                .request(Op::Capture(Capture {
                    id,
                    format: Some(CaptureFormat::Grid),
                    history_rows: Some(history),
                    unwrap: None,
                }))
                .unwrap_or_else(|e| req_err(&src, e));
            println!("{}", serde_json::to_string(&r).expect("a grid as JSON"));
        }
        Cmd::Capture { id, history, vt, grid: false } => {
            let mut c = connect_source(&src, false, false);
            let r: CaptureReply = c
                .request(Op::Capture(Capture {
                    id,
                    format: Some(if vt { CaptureFormat::Vt } else { CaptureFormat::Plain }),
                    history_rows: Some(history),
                    unwrap: None,
                }))
                .unwrap_or_else(|e| req_err(&src, e));
            print!("{}", r.text);
            if !r.text.ends_with('\n') {
                println!();
            }
        }
        Cmd::Send { id, text } => {
            let bytes = text.map_or_else(stdin_all, String::into_bytes);
            let (mut c, handle) = writer(&src, &id, None);
            for chunk in bytes.chunks(1 << 20) {
                c.input(handle, chunk).unwrap_or_else(|e| req_err(&src, ClientError::Io(e)));
            }
            done_writing(&src, &mut c, handle);
        }
        Cmd::Key { option_as_alt, id, chords } => {
            let keys: Vec<Key> = chords.iter().map(|k| g3d_wire::chord::parse(k).unwrap_or_else(|e| die(e))).collect();
            let (mut c, handle) = writer(&src, &id, Some("key"));
            if !option_as_alt.is_auto() && !c.welcome.features.iter().any(|f| f == "option_as_alt") {
                die(format!("{} has no `option_as_alt` (protocol 1.3); upgrade it (g3d upgrade)", c.welcome.daemon));
            }
            for mut k in keys {
                k.handle = handle;
                k.option_as_alt = option_as_alt;
                let _: WrittenReply = c.request(Op::Key(k)).unwrap_or_else(|e| req_err(&src, e));
            }
            done_writing(&src, &mut c, handle);
        }
        Cmd::Mouse { id, action, button, col, row, mods } => {
            let (mut c, handle) = writer(&src, &id, Some("mouse"));
            let r: WrittenReply = c
                .request(Op::Mouse(Mouse { handle, action, button, col, row, mods }))
                .unwrap_or_else(|e| req_err(&src, e));
            if r.written == 0 {
                eprintln!("g3d: {id}'s program didn't ask to hear that (nothing sent)");
            }
            done_writing(&src, &mut c, handle);
        }
        Cmd::Paste { id, text, allow_unsafe, chunk } => {
            let (mut c, handle) = writer(&src, &id, Some("paste"));
            let input: Box<dyn Read> = match text {
                Some(t) => Box::new(std::io::Cursor::new(t.into_bytes())),
                None => Box::new(std::io::stdin()),
            };
            paste(&src, &mut c, handle, input, chunk, allow_unsafe);
            done_writing(&src, &mut c, handle);
        }
        Cmd::Rename { mut args, clear } => {
            let label = if clear {
                String::new()
            } else {
                args.pop().unwrap_or_else(|| usage("g3d rename: give the label (or --clear)"))
            };
            let id = match (args.pop(), &own_id) {
                (Some(id), _) => id,
                (None, Some(own)) => own.clone(),
                (None, None) => usage(
                    "g3d rename: name the terminal (outside a termd terminal, or with --ns, --socket or --fd, \
                     there is no own terminal to label)",
                ),
            };
            if !args.is_empty() {
                usage("g3d rename: [ID] LABEL, or [ID] --clear");
            }
            let mut c = connect_source(&src, false, false);
            if !has_feature(&c, "label") {
                die(format!("{} has no `label` (protocol 1.13); upgrade it (g3d upgrade)", c.welcome.daemon));
            }
            let r: SetLabelReply = c.request(Op::SetLabel(SetLabel { id, label })).unwrap_or_else(|e| req_err(&src, e));
            if r.label.is_empty() {
                println!("{}: no label", r.id);
            } else {
                println!("{}: {}", r.id, r.label);
            }
        }
        Cmd::Kill { id, signal } => {
            let mut c = connect_source(&src, false, false);
            let _: Empty = c.request(Op::Kill(Kill { id, signal })).unwrap_or_else(|e| req_err(&src, e));
        }
        Cmd::Stop => {
            let mut c = connect_source(&src, false, false);
            let _: Empty = c.request(Op::Stop).unwrap_or_else(|e| req_err(&src, e));
        }
        Cmd::Capabilities { .. } => unreachable!("handled before source resolution"),
        Cmd::Upgrade { all: false, binary, holder, rescue } => match &src {
            Source::Target(target) => upgrade(target, binary, holder, rescue),
            Source::Fd(_) => {
                eprintln!("g3d: upgrade cannot run over --fd (use --ns or --socket)");
                std::process::exit(2);
            }
        },
        Cmd::Upgrade { all: true, .. } => unreachable!("handled before source resolution"),
        Cmd::Status { json, follow, interval } => status(&src, json, follow, interval, window),
        Cmd::Attach { id, take, restore, if_vacant, detach_key } => {
            let role = if take { Role::Own } else { Role::Attach };
            attach(&src, &id, AttachOpts { role, restore, if_vacant }, parse_key(&detach_key), window);
        }
        Cmd::Watch { id, detach_key } => attach(
            &src,
            &id,
            AttachOpts { role: Role::Watch, restore: false, if_vacant: false },
            parse_key(&detach_key),
            window,
        ),
    }
}

/// `g3d paste`: the text streamed as one paste in chunks (PROTOCOL.md "`paste`", `more`), each sent
/// once the last one's bytes are in termd's input buffer, so a paste of any size goes through at
/// the program's pace with bounded memory on both sides. A daemon without `paste_stream` (before
/// protocol 1.5) gets the whole text as one request, which `max_frame` bounds.
fn paste(target_src: &Source, c: &mut Client, handle: u32, mut src: Box<dyn Read>, chunk: usize, allow_unsafe: bool) {
    let send = |c: &mut Client, text: String, more: bool| {
        let op =
            Op::Paste(Paste { handle, text, allow_unsafe: allow_unsafe.then_some(true), more: more.then_some(true) });
        match c.request::<WrittenReply>(op) {
            Ok(_) => {}
            Err(e) if e.code() == Some(code::UNSAFE_PASTE) => die(format!("{e} (g3d paste --unsafe)")),
            Err(e) => req_err(target_src, e),
        }
    };
    if !c.welcome.features.iter().any(|f| f == "paste_stream") {
        let mut b = Vec::new();
        src.read_to_end(&mut b).unwrap_or_else(|e| die(format!("stdin: {e}")));
        let text =
            String::from_utf8(b).unwrap_or_else(|_| die("paste takes text: stdin isn't UTF-8 (g3d send writes bytes)"));
        return send(c, text, false);
    }
    // A control character is six bytes as JSON (`\u0003`): a chunk of them must still fit.
    let chunk = g3d_wire::paste::chunk_budget(c.welcome.max_frame as usize, chunk);
    let mut buf: Vec<u8> = Vec::with_capacity(chunk + 4);
    let mut ready: Option<String> = None;
    loop {
        let have = buf.len();
        buf.resize(chunk, 0);
        let n = match src.read(&mut buf[have..]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                buf.truncate(have);
                continue;
            }
            Err(e) => die(format!("stdin: {e}")),
        };
        buf.truncate(have + n);
        if n == 0 && buf.is_empty() {
            break;
        }
        // A chunk ends on a character's boundary; the rest of a character waits for the next.
        let cut = match std::str::from_utf8(&buf) {
            Ok(_) => buf.len(),
            Err(e) if e.error_len().is_none() && n > 0 => e.valid_up_to(),
            Err(_) => die("paste takes text: stdin isn't UTF-8 (g3d send writes bytes)"),
        };
        if cut == 0 && n > 0 {
            continue;
        }
        let rest = buf.split_off(cut);
        let text = String::from_utf8(std::mem::replace(&mut buf, rest)).expect("checked above");
        if let Some(prev) = ready.replace(text) {
            send(c, prev, true);
        }
        if n == 0 {
            break;
        }
    }
    send(c, ready.unwrap_or_default(), false);
}

fn stdin_all() -> Vec<u8> {
    let mut b = Vec::new();
    std::io::stdin().read_to_end(&mut b).unwrap_or_else(|e| die(format!("stdin: {e}")));
    b
}

/// A connection that may type into terminal `id` (an input-only `attach` subscription), and its
/// handle. `feature` is the daemon feature the command needs beyond `INPUT`.
fn writer(src: &Source, id: &str, feature: Option<&str>) -> (Client, u32) {
    let mut c = connect_source(src, false, false);
    if let Some(f) = feature
        && !c.welcome.features.iter().any(|x| x == f)
    {
        let since = if f == "mouse" { "1.4" } else { "1.2" };
        die(format!("{} has no `{f}` op (protocol {since}); upgrade it (g3d upgrade)", c.welcome.daemon));
    }
    let sub: SubscribeReply = c
        .request(Op::Subscribe(Subscribe {
            id: id.to_owned(),
            mode: Mode::None,
            role: Role::Attach,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
            state_events: None,
            suspended: None,
            last_created_at: None,
            pace_hz: None,
        }))
        .unwrap_or_else(|e| req_err(src, e));
    (c, sub.handle)
}

/// Ends a write: `unsubscribe` goes through the terminal's owner after everything sent before
/// it, so its reply means the input was taken, and any `error` event about it came first.
fn done_writing(src: &Source, c: &mut Client, handle: u32) {
    let _: Empty = c.request(Op::Unsubscribe(HandleOnly { handle })).unwrap_or_else(|e| req_err(src, e));
    for f in c.take_backlog() {
        if f.ty == ty::EVENT
            && f.stream == handle
            && let Ok(Event::Error { code, message }) = serde_json::from_slice(&f.payload)
        {
            die(format!("{code}: {message}"));
        }
    }
}

/// A `mouse` action as typed: press, release or move.
fn parse_mouse_action(s: &str) -> Result<MouseAction, String> {
    match s {
        "press" => Ok(MouseAction::Press),
        "release" => Ok(MouseAction::Release),
        "move" => Ok(MouseAction::Move),
        _ => Err(format!("press, release or move, not {s:?}")),
    }
}

/// `^X` → the control byte; a single character → itself.
fn parse_key(s: &str) -> u8 {
    let b = s.as_bytes();
    match b {
        [b'^', c] => c.to_ascii_uppercase() ^ 0x40,
        [c] => *c,
        _ => die(format!("--detach-key {s:?}: give ^X or one character")),
    }
}

/// Exit status when `g3d attach --take` loses ownership to another client: distinct from 0 (clean
/// detach, terminal exit, or namespace exiting), 1 (operational error), 2 (CLI usage error), and
/// 4 (`--if-vacant` refusal).
const EXIT_DEMOTED: i32 = 3;
/// Exit status when `g3d attach --take --if-vacant` is refused because another client owns the
/// terminal.
const EXIT_OWNED: i32 = 4;

/// Exit status when an internal panic fires while attached (after restoring the tty).
const EXIT_PANIC: i32 = 101;

/// What the tty held before attach, put back exactly once on the way out.
static SAVED: Mutex<Option<Termios>> = Mutex::new(None);
/// Notices queued while in raw mode (e.g. a transient lease ending on upgrade or generation
/// change), printed cleanly on stderr after leaving raw mode in [`leave`] or on panic.
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Serializes [`leave`] and the attach panic hook so concurrent exit paths (e.g. a reply arriving
/// alongside a second detach chord, signal, or panic) never race `std::process::exit` ahead of tty
/// restoration and stderr output.
static LEAVING: Mutex<()> = Mutex::new(());
/// Guards stdout writes while attached. The inner `bool` becomes `true` once `leave()` starts so
/// the output thread never writes after `RESET`. `leave()` uses `try_lock()` so a blocked stdout
/// never stops exit.
static STDOUT_GATE: Mutex<bool> = Mutex::new(false);
/// Fast flag complementing `STDOUT_GATE`: set before `try_lock()` so the output thread stops
/// writing even if stdout was momentarily busy when exit began.
static LEAVING_STDOUT: AtomicBool = AtomicBool::new(false);
/// Guards stderr writes in [`leave`] and the panic hook so `try_lock()` avoids blocking.
static STDERR_GATE: Mutex<()> = Mutex::new(());
/// Leaves the viewer's terminal as a shell expects it: any unfinished escape sequence aborted,
/// synchronized output off, main screen, modes off, cleared.
const RESET: &[u8] =
    b"\x18\x1b\\\x1b[?2026l\x1b[?1049l\x1b[!p\x1b[?7h\x1b[?25h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\
\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[0m\x1b[H\x1b[2J";

fn queue_notice(msg: String) {
    NOTICES.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
}

fn try_lock_unpoisoned<T>(m: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// Writes filtered PTY output under `gate`, skipping all writes once `leave()` has started so no
/// terminal output can ever land after `RESET`.
fn write_attached_stdout<W: Write>(
    gate: &Mutex<bool>,
    leaving: &AtomicBool,
    w: &mut W,
    buf: &[u8],
) -> std::io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let left = gate.lock().unwrap_or_else(|e| e.into_inner());
    if *left || leaving.load(Ordering::SeqCst) {
        return Ok(());
    }
    w.write_all(buf)?;
    w.flush()
}

/// Restores the saved tty attributes first (no stdout needed, `TCSANOW` never waits for blocked
/// output), then writes `RESET` only if `STDOUT_GATE` can be taken via `try_lock()`, and prints
/// queued notices (plus optional final `msg`) only if `STDERR_GATE` can be taken via `try_lock()`.
/// Idempotent: each of `SAVED` and `NOTICES` is taken once. Never waits on the output thread.
fn restore_tty_and_notices(msg: Option<&str>) {
    let restored_tty = if let Some(t) = SAVED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Now, &t);
        true
    } else {
        false
    };
    LEAVING_STDOUT.store(true, Ordering::SeqCst);
    if let Some(mut left) = try_lock_unpoisoned(&STDOUT_GATE) {
        *left = true;
        if restored_tty {
            let mut out = std::io::stdout();
            let _ = out.write_all(RESET);
            let _ = out.flush();
        }
    }
    let notices = std::mem::take(&mut *NOTICES.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(_err_guard) = try_lock_unpoisoned(&STDERR_GATE) {
        let mut err = std::io::stderr();
        for n in notices {
            let _ = writeln!(err, "{n}");
        }
        if let Some(m) = msg {
            let _ = writeln!(err, "{m}");
        }
        let _ = err.flush();
    }
}

/// Installs a panic hook while attached that takes `LEAVING`, restores the tty and prints queued
/// notices without blocking on a wedged stdout, chains to the default panic hook, and exits `101`
/// so a panic on the output or signal thread never leaves the process alive reading stdin.
fn install_attach_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _guard = LEAVING.lock().unwrap_or_else(|e| e.into_inner());
        restore_tty_and_notices(None);
        if let Some(_err_guard) = try_lock_unpoisoned(&STDERR_GATE) {
            prev(info);
        }
        std::process::exit(EXIT_PANIC);
    }));
}

fn leave(msg: &str, code: i32) -> ! {
    let _guard = LEAVING.lock().unwrap_or_else(|e| e.into_inner());
    restore_tty_and_notices(Some(msg));
    std::process::exit(code);
}

fn local_size() -> Option<(u16, u16)> {
    termios::tcgetwinsize(std::io::stdout()).ok().filter(|w| w.ws_col > 0 && w.ws_row > 0).map(|w| (w.ws_col, w.ws_row))
}

static NEXT_REQ: AtomicU64 = AtomicU64::new(1 << 32);

#[derive(Clone, Copy)]
struct AttachOpts {
    role: Role,
    restore: bool,
    if_vacant: bool,
}

/// Active 1.9 transient lease held by this `attach` session.
struct TransientLease {
    generation: Option<u64>,
    token: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetachKind {
    /// 1.9 transient lease `release`: EOF on the connection already restores size and prior owner.
    TransientRelease,
    /// 1.8 `--take --restore` fallback `resize`: a dropped connection or refusal means the
    /// pre-take size could not be restored.
    FallbackResize(u16, u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DetachOutcome {
    Clean,
    RestoreFailed(String),
}

struct PendingDetach {
    conn_id: u64,
    req: u64,
    kind: DetachKind,
    tx: mpsc::Sender<DetachOutcome>,
}

/// Shared connection, ownership, lease, and clean-detach state across the output, input, and
/// signal threads. Lock order when both locks are taken: `state` before `writer`.
struct AttachState {
    conn_id: u64,
    handle: u32,
    connected: bool,
    output_dead: bool,
    role: Role,
    /// Active 1.9 transient lease, when `--take --restore` was granted one by the daemon.
    transient: Option<TransientLease>,
    /// 1.8 `--take --restore` fallback: pre-take `(cols, rows)` to resize back to on clean detach.
    fallback_size: Option<(u16, u16)>,
    /// True once clean detach has begun: stops further `SIGWINCH` resizes and stdin `INPUT`.
    detaching: bool,
    /// Clean-detach request awaiting its `REPLY`, connection EOF/error, output-thread exit, or an
    /// abort trigger (second chord, stdin EOF, second `SIGTERM`, or `SIGHUP`).
    pending_detach: Option<PendingDetach>,
    /// Recorded detach outcome once resolved by `REPLY` (or connection EOF / output-thread exit),
    /// so a racing abort or `SIGHUP` after a confirmed restore still exits `0`.
    detach_result: Option<DetachOutcome>,
}

/// Drop guard held by the output thread so that however it exits (normal return or panic), any
/// in-flight `pending_detach` is taken and awakened immediately rather than hanging `rx.recv()`.
struct OutputExitGuard<'a>(&'a Mutex<AttachState>);

impl Drop for OutputExitGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.output_dead = true;
        st.connected = false;
        if let Some(p) = st.pending_detach.take() {
            let outcome = match p.kind {
                DetachKind::TransientRelease => DetachOutcome::Clean,
                DetachKind::FallbackResize(cols, rows) => DetachOutcome::RestoreFailed(format!(
                    "detached, but could not restore {cols}x{rows} (output thread ended)"
                )),
            };
            st.detach_result = Some(outcome.clone());
            let _ = p.tx.send(outcome);
        }
    }
}

/// Resolves an in-flight `pending_detach` from a matching `REPLY`, recording `detach_result` under
/// `state` before notifying the waiter so a racing abort or `SIGHUP` sees the confirmed outcome.
fn resolve_detach_reply(state: &Mutex<AttachState>, cur_conn_id: u64, req: u64, ok: bool, err: Option<WireError>) {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    let matched = if st.pending_detach.as_ref().is_some_and(|p| p.conn_id == cur_conn_id && p.req == req) {
        st.pending_detach.take()
    } else {
        None
    };
    let Some(p) = matched else {
        return;
    };
    let outcome = if ok {
        DetachOutcome::Clean
    } else {
        match p.kind {
            DetachKind::TransientRelease => {
                if err.as_ref().is_some_and(|e| e.code == code::NOT_OWNER || e.code == code::BUSY) {
                    DetachOutcome::Clean
                } else {
                    let msg = err.map_or_else(|| "release refused".into(), |e| format!("release failed: {e}"));
                    DetachOutcome::RestoreFailed(msg)
                }
            }
            DetachKind::FallbackResize(cols, rows) => {
                let why = err.map_or_else(|| "daemon refused resize".into(), |e| e.to_string());
                DetachOutcome::RestoreFailed(format!("detached, but could not restore {cols}x{rows} ({why})"))
            }
        }
    };
    st.detach_result = Some(outcome.clone());
    drop(st);
    let _ = p.tx.send(outcome);
}

enum DetachStart {
    /// No reply wait needed (no lease, already disconnected, `SIGHUP`, or write error).
    Done { msg: String, code: i32 },
    /// Request written on `conn_id`; wait on `rx` for reply, EOF, or output-thread exit.
    Wait { kind: DetachKind, rx: mpsc::Receiver<DetachOutcome> },
    /// Another detach trigger already started waiting; a second chord or stdin EOF aborts the wait.
    AlreadyDetaching(Option<DetachKind>),
}

fn has_feature(c: &Client, feat: &str) -> bool {
    c.welcome.features.iter().any(|f| f == feat)
}

fn format_owned(id: &str, w: &WireError) -> String {
    if let Some(o) = &w.owner {
        let kind = if o.transient { "transient" } else { "durable" };
        let who = if o.client.is_empty() { "<unnamed>" } else { o.client.as_str() };
        format!("g3d: {id} is already owned by {who} (conn {}, {kind})", o.conn)
    } else {
        format!("g3d: {id} is already owned ({})", w.message)
    }
}

/// Subscribes `attach`/`watch` with the requested role and 1.9 ownership options.
fn subscribe(
    c: &mut Client,
    id: &str,
    role: Role,
    if_vacant: bool,
    transient: bool,
    lease: Option<String>,
) -> Result<SubscribeReply, ClientError> {
    let size = if role == Role::Own { local_size() } else { None };
    c.request(Op::Subscribe(Subscribe {
        id: id.to_owned(),
        mode: Mode::Raw,
        role,
        history_rows: None,
        flow: Some(Flow::Lossy),
        cols: size.map(|s| s.0),
        rows: size.map(|s| s.1),
        if_vacant: if_vacant.then_some(true),
        transient: transient.then_some(true),
        lease,
        viewport: None,
        state_events: None,
        suspended: None,
        last_created_at: None,
        pace_hz: None,
    }))
}

/// Sends a `SIGWINCH` resize under the `state -> writer` lock order so it can never land after
/// `begin_detach` sets `st.detaching = true` and writes a 1.8 fallback restore resize.
fn send_sigwinch_resize<W: Write>(writer: &Mutex<(u64, W)>, state: &Mutex<AttachState>, cols: u16, rows: u16) -> bool {
    let st = state.lock().unwrap_or_else(|e| e.into_inner());
    if !st.connected || st.role != Role::Own || st.detaching || st.pending_detach.is_some() {
        return false;
    }
    let req = NEXT_REQ.fetch_add(1, Ordering::SeqCst);
    let payload =
        frame::encode_json(ty::REQUEST, 0, &Request { req, op: Op::Resize(Resize { handle: st.handle, cols, rows }) });
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    if w.0 == st.conn_id {
        let _ = w.1.write_all(&payload);
        true
    } else {
        false
    }
}

/// Begins a clean detach (`Ctrl-\ Ctrl-\`, stdin EOF, `SIGTERM`, or `SIGHUP`), holding `state`
/// across the `writer` write (`state -> writer` lock order) so neither `SIGWINCH` nor a reconnect
/// swap can interleave after `st.detaching = true`.
///
/// When `wait_reply` is `false` (`SIGHUP`: the terminal is gone), never waits for a reply: on 1.9
/// the connection's EOF restores immediately; on the 1.8 fallback, writes the restore resize first.
fn begin_detach<W: Write>(
    id: &str,
    writer: &Mutex<(u64, W)>,
    state: &Mutex<AttachState>,
    wait_reply: bool,
) -> DetachStart {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    let kind = if st.role == Role::Own && st.transient.is_some() {
        Some(DetachKind::TransientRelease)
    } else if st.role == Role::Own
        && let Some((cols, rows)) = st.fallback_size
    {
        Some(DetachKind::FallbackResize(cols, rows))
    } else {
        None
    };

    if st.detaching {
        if let Some(ref outcome) = st.detach_result {
            return match outcome {
                DetachOutcome::Clean => DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 },
                DetachOutcome::RestoreFailed(why) => DetachStart::Done { msg: format!("g3d: {id}: {why}"), code: 1 },
            };
        }
        let active_kind = st.pending_detach.as_ref().map(|p| p.kind).or(kind);
        if !wait_reply {
            return match active_kind {
                None | Some(DetachKind::TransientRelease) => {
                    DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 }
                }
                Some(DetachKind::FallbackResize(cols, rows)) => DetachStart::Done {
                    msg: format!("g3d: {id}: detached, but restore of {cols}x{rows} was not confirmed"),
                    code: 1,
                },
            };
        }
        return DetachStart::AlreadyDetaching(active_kind);
    }

    st.detaching = true;

    let Some(kind) = kind else {
        return DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 };
    };

    if !wait_reply {
        match kind {
            // 1.9: exiting closes the socket and termd's immediate EOF restore handles restoration.
            DetachKind::TransientRelease => {
                return DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 };
            }
            // 1.8 fallback: send the resize-back frame first without waiting for a reply. Because
            // the restore is unconfirmed on 1.8, exit 1 with the consistent unconfirmed note.
            DetachKind::FallbackResize(cols, rows) => {
                if !st.connected {
                    return DetachStart::Done {
                        msg: format!("g3d: {id}: detached, but could not restore {cols}x{rows} (not connected)"),
                        code: 1,
                    };
                }
                let req = NEXT_REQ.fetch_add(1, Ordering::SeqCst);
                let payload = frame::encode_json(
                    ty::REQUEST,
                    0,
                    &Request { req, op: Op::Resize(Resize { handle: st.handle, cols, rows }) },
                );
                let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
                let res = if w.0 == st.conn_id {
                    w.1.write_all(&payload)
                } else {
                    Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "connection changed"))
                };
                return match res {
                    Ok(()) => DetachStart::Done {
                        msg: format!("g3d: {id}: detached, but restore of {cols}x{rows} was not confirmed"),
                        code: 1,
                    },
                    Err(e) => DetachStart::Done {
                        msg: format!("g3d: {id}: detached, but could not restore {cols}x{rows} ({e})"),
                        code: 1,
                    },
                };
            }
        }
    }

    if !st.connected || st.output_dead {
        return match kind {
            // The 1.9 connection already dropped (or output thread ended), so termd's EOF restore runs.
            DetachKind::TransientRelease => DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 },
            DetachKind::FallbackResize(cols, rows) => DetachStart::Done {
                msg: format!("g3d: {id}: detached, but could not restore {cols}x{rows} (not connected)"),
                code: 1,
            },
        };
    }

    let (tx, rx) = mpsc::channel();
    let req = NEXT_REQ.fetch_add(1, Ordering::SeqCst);
    let conn_id = st.conn_id;
    let handle = st.handle;
    let op = match kind {
        DetachKind::TransientRelease => Op::Release(Release { handle, restore: None }),
        DetachKind::FallbackResize(cols, rows) => Op::Resize(Resize { handle, cols, rows }),
    };
    let payload = frame::encode_json(ty::REQUEST, 0, &Request { req, op });
    let write_res = {
        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert_eq!(w.0, conn_id);
        w.1.write_all(&payload)
    };
    match write_res {
        Ok(()) => {
            st.pending_detach = Some(PendingDetach { conn_id, req, kind, tx });
            DetachStart::Wait { kind, rx }
        }
        Err(e) => match kind {
            DetachKind::TransientRelease => DetachStart::Done { msg: format!("[detached from {id}]"), code: 0 },
            DetachKind::FallbackResize(cols, rows) => DetachStart::Done {
                msg: format!("g3d: {id}: detached, but could not restore {cols}x{rows} ({e})"),
                code: 1,
            },
        },
    }
}

fn finish_detach_wait(id: &str, kind: DetachKind, rx: mpsc::Receiver<DetachOutcome>) -> ! {
    match rx.recv() {
        Ok(DetachOutcome::Clean) => leave(&format!("[detached from {id}]"), 0),
        Ok(DetachOutcome::RestoreFailed(why)) => leave(&format!("g3d: {id}: {why}"), 1),
        Err(_) => match kind {
            DetachKind::TransientRelease => leave(&format!("[detached from {id}]"), 0),
            DetachKind::FallbackResize(cols, rows) => {
                leave(&format!("g3d: {id}: detached, but could not restore {cols}x{rows} (connection closed)"), 1)
            }
        },
    }
}

/// Called when a second `Ctrl-\ Ctrl-\` or stdin EOF arrives while waiting for the daemon's
/// detach reply: exits `0` on 1.9 (EOF restores) and `1` on the 1.8 fallback (unconfirmed).
fn abort_detach_wait(id: &str, kind: Option<DetachKind>) -> ! {
    match kind {
        None | Some(DetachKind::TransientRelease) => leave(&format!("[detached from {id}]"), 0),
        Some(DetachKind::FallbackResize(cols, rows)) => {
            leave(&format!("g3d: {id}: detached, but restore of {cols}x{rows} was not confirmed"), 1)
        }
    }
}

/// `g3d attach` / `g3d watch`. A restart of termd's engine (a crash, an upgrade) is ridden by the
/// rule every client follows (PROTOCOL.md "Restarts"): reconnect, the same instance, subscribe
/// again by id; the `REPAINT` brings the screen back. Keys typed while it reconnects are dropped
/// (input is at most once). It ends when the terminal does, the namespace goes, or no engine
/// answers within `window`.
fn attach(src: &Source, id: &str, opts: AttachOpts, detach: u8, window: Duration) {
    let mut c = connect_source(src, true, false);
    let tty = termios::isatty(std::io::stdin()) && termios::isatty(std::io::stdout());
    if opts.if_vacant && !has_feature(&c, "take_if_vacant") {
        eprintln!(
            "g3d: --if-vacant requires protocol 1.9 (feature `take_if_vacant`); {} does not support it",
            c.welcome.daemon
        );
        std::process::exit(2);
    }
    let use_transient =
        opts.role == Role::Own && opts.restore && has_feature(&c, "transient_take") && has_feature(&c, "release");
    let fallback_size = if opts.role == Role::Own && opts.restore && !use_transient {
        match c.request::<ListReply>(Op::List) {
            Ok(l) => l.terminals.into_iter().find(|t| t.id == id).map(|t| (t.cols, t.rows)),
            Err(e) => match src {
                Source::Fd(fd) if e.code() == Some(code::EXITING) || is_reconnectable_err(&e) => {
                    exit_fd_err(*fd, &e, true, false, FdPhase::PreLive);
                }
                _ => None,
            },
        }
    } else {
        None
    };
    // Install SIGTERM/SIGHUP (and SIGWINCH for owners) BEFORE subscribing so signals arriving as
    // soon as subscription takes effect (even with a blocked stdout) are queued by signal-hook
    // rather than killing the process via the default disposition.
    let mut sigs = vec![signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP];
    if opts.role == Role::Own {
        sigs.push(signal_hook::consts::SIGWINCH);
    }
    let mut signals = signal_hook::iterator::Signals::new(&sigs).unwrap_or_else(|e| die(format!("signals: {e}")));
    let sub = match subscribe(&mut c, id, opts.role, opts.if_vacant, use_transient, None) {
        Ok(s) => s,
        Err(ClientError::Wire(w)) if w.code == code::OWNED => {
            eprintln!("{}", format_owned(id, &w));
            std::process::exit(EXIT_OWNED);
        }
        Err(e) => match src {
            Source::Fd(fd) => exit_fd_err(*fd, &e, true, false, FdPhase::PreLive),
            Source::Target(_) => die(e),
        },
    };
    if opts.role != Role::Own
        && let Some((lc, lr)) = local_size()
        && (lc < sub.cols || lr < sub.rows)
    {
        let warn = format!(
            "g3d: {id} is {}x{} and this window is {lc}x{lr}: lines will wrap wrong. \
             Enlarge the window, or attach with --take to make the terminal this size.",
            sub.cols, sub.rows
        );
        eprintln!("{warn}");
        queue_notice(warn);
    }
    let write_stream = c.try_clone_stream().unwrap_or_else(|e| die(e));
    if tty {
        let saved = termios::tcgetattr(std::io::stdin()).unwrap_or_else(|e| die(format!("tty: {e}")));
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(std::io::stdin(), OptionalActions::Flush, &raw).unwrap_or_else(|e| die(format!("tty: {e}")));
        *SAVED.lock().unwrap() = Some(saved);
    }
    install_attach_panic_hook();
    // The connection's write side (tagged with connection epoch) and shared attach state.
    let writer: &'static Mutex<(u64, UnixStream)> = Box::leak(Box::new(Mutex::new((1, write_stream))));
    let initial_transient = (use_transient && sub.transient == Some(true))
        .then(|| TransientLease { generation: sub.generation.or(c.welcome.generation), token: sub.lease.clone() });
    let state: &'static Mutex<AttachState> = Box::leak(Box::new(Mutex::new(AttachState {
        conn_id: 1,
        handle: sub.handle,
        connected: true,
        output_dead: false,
        role: sub.role,
        transient: initial_transient,
        fallback_size,
        detaching: false,
        pending_detach: None,
        detach_result: None,
    })));
    let name = id.to_owned();
    let src = src.clone();

    // Signals: SIGWINCH follows window size; SIGTERM cleanly detaches (waiting for reply; a second
    // SIGTERM aborts the wait); SIGHUP cleanly detaches without waiting (1.8 sends resize-back
    // first and exits 1 unconfirmed; 1.9 EOF restores and exits 0).
    let sig_id = id.to_owned();
    let sig_role = opts.role;
    std::thread::spawn(move || {
        let mut last = if sig_role == Role::Own { local_size() } else { None };
        for sig in signals.forever() {
            match sig {
                signal_hook::consts::SIGWINCH => {
                    let now = local_size();
                    if now != last {
                        if let Some((cols, rows)) = now {
                            send_sigwinch_resize(writer, state, cols, rows);
                        }
                        last = now;
                    }
                }
                signal_hook::consts::SIGTERM => match begin_detach(&sig_id, writer, state, true) {
                    DetachStart::Done { msg, code } => leave(&msg, code),
                    DetachStart::Wait { kind, rx } => {
                        let wait_id = sig_id.clone();
                        std::thread::spawn(move || finish_detach_wait(&wait_id, kind, rx));
                    }
                    DetachStart::AlreadyDetaching(kind) => abort_detach_wait(&sig_id, kind),
                },
                signal_hook::consts::SIGHUP => match begin_detach(&sig_id, writer, state, false) {
                    DetachStart::Done { msg, code } => leave(&msg, code),
                    DetachStart::Wait { .. } | DetachStart::AlreadyDetaching(_) => {
                        unreachable!("begin_detach with wait_reply=false always returns Done")
                    }
                },
                _ => {}
            }
        }
    });

    // Output: frames → query filter → this tty.
    std::thread::spawn(move || {
        let _exit_guard = OutputExitGuard(state);
        let mut filter = QueryFilter::new();
        let mut instance = c.welcome.instance.clone();
        let mut cur_conn_id: u64 = 1;
        let mut cur_handle: u32 = sub.handle;
        let mut out = std::io::stdout();
        let mut buf = Vec::with_capacity(64 * 1024);
        loop {
            let f = match c.next_frame() {
                Ok(f) => f,
                Err(why) => {
                    // Mark disconnected and resolve any pending clean-detach on this connection
                    // immediately (no reconnect when the user is already detaching).
                    {
                        let mut st = state.lock().unwrap();
                        st.connected = false;
                        if let Some(p) = st.pending_detach.take() {
                            let outcome = match p.kind {
                                DetachKind::TransientRelease => DetachOutcome::Clean,
                                DetachKind::FallbackResize(cols, rows) => DetachOutcome::RestoreFailed(format!(
                                    "detached, but could not restore {cols}x{rows} ({why})"
                                )),
                            };
                            st.detach_result = Some(outcome.clone());
                            let _ = p.tx.send(outcome);
                            return;
                        }
                        if st.detaching {
                            return;
                        }
                    }
                    if why.code() == Some(code::EXITING) {
                        leave(&format!("g3d: {why}"), 0);
                    }
                    let target = match &src {
                        Source::Target(target) => target,
                        Source::Fd(_) => {
                            if is_reconnectable_err(&why) {
                                leave(
                                    &format!("g3d: {why} (connection lost; the caller may reconnect)"),
                                    EXIT_RECONNECT,
                                );
                            }
                            leave(&format!("g3d: {why}"), 1);
                        }
                    };
                    let planned = why.code() == Some(code::RESTART);
                    c = match start::reconnect(target, "g3d", planned, instance.as_deref(), window) {
                        Reconnect::Connected(c) => *c,
                        Reconnect::Exiting(e) => leave(&format!("g3d: {e}"), 0),
                        Reconnect::Failed(gone) => leave(&format!("g3d: {why}; {gone}"), 1),
                    };
                    instance = c.welcome.instance.clone();
                    let (req_role, req_if_vacant, req_transient, req_lease, lease_ended) = {
                        let st = state.lock().unwrap();
                        if st.detaching {
                            return;
                        }
                        match &st.transient {
                            Some(tl)
                                if tl.generation.is_some()
                                    && c.welcome.generation == tl.generation
                                    && tl.token.is_some() =>
                            {
                                (Role::Own, opts.if_vacant, true, tl.token.clone(), false)
                            }
                            Some(_) => (Role::Attach, false, false, None, true),
                            None => (st.role, st.role == Role::Own && opts.if_vacant, false, None, false),
                        }
                    };
                    if req_if_vacant && !has_feature(&c, "take_if_vacant") {
                        leave(
                            &format!(
                                "g3d: --if-vacant requires protocol 1.9 (feature `take_if_vacant`); {} does not support it",
                                c.welcome.daemon
                            ),
                            2,
                        );
                    }
                    match subscribe(&mut c, &name, req_role, req_if_vacant, req_transient, req_lease) {
                        Ok(s) => {
                            let new_stream = c.try_clone_stream().unwrap_or_else(|e| leave(&format!("g3d: {e}"), 1));
                            let mut st = state.lock().unwrap();
                            if st.detaching {
                                return;
                            }
                            cur_conn_id += 1;
                            cur_handle = s.handle;
                            st.conn_id = cur_conn_id;
                            st.handle = s.handle;
                            st.connected = true;
                            st.role = s.role;
                            if lease_ended {
                                st.transient = None;
                                st.fallback_size = None;
                            } else if req_transient && s.transient == Some(true) {
                                st.transient = Some(TransientLease {
                                    generation: s.generation.or(c.welcome.generation),
                                    token: s.lease.clone(),
                                });
                            } else if req_transient {
                                st.transient = None;
                            }
                            *writer.lock().unwrap() = (cur_conn_id, new_stream);
                            drop(st);
                            if lease_ended {
                                queue_notice(format!("g3d: {name}: transient lease ended (daemon generation changed)"));
                            }
                        }
                        Err(ClientError::Wire(w)) if w.code == code::OWNED => {
                            leave(&format_owned(&name, &w), EXIT_OWNED)
                        }
                        Err(e) if e.code() == Some(code::NO_TERMINAL) => leave(&format!("[{name} exited]"), 0),
                        Err(e) if e.code() == Some(code::EXITING) => leave(&format!("g3d: {e}"), 0),
                        Err(e) => leave(&format!("g3d: subscribe {name} again after {why}: {e}"), 1),
                    }
                    // The REPAINT that follows starts the screen over.
                    filter = QueryFilter::new();
                    continue;
                }
            };
            if f.stream != cur_handle && f.ty != ty::REPLY {
                continue;
            }
            buf.clear();
            match f.ty {
                ty::OUTPUT => {
                    if let Some((_, b)) = frame::parse_output(&f.payload) {
                        filter.filter(b, &mut buf);
                    }
                }
                ty::REPAINT => {
                    if let Some((_, vt)) = frame::parse_repaint(&f.payload) {
                        filter = QueryFilter::new();
                        filter.filter(vt, &mut buf);
                    }
                }
                ty::REPLY => {
                    if let Ok(head) = serde_json::from_slice::<ReplyHead>(&f.payload) {
                        let err = (!head.ok)
                            .then(|| serde_json::from_slice::<ReplyErr>(&f.payload).ok().map(|r| r.error))
                            .flatten();
                        resolve_detach_reply(state, cur_conn_id, head.req, head.ok, err);
                    }
                }
                ty::EVENT => match serde_json::from_slice::<Event>(&f.payload) {
                    Ok(Event::Closed { .. }) => {
                        leave(&format!("[{name} exited]"), 0);
                    }
                    Ok(Event::Role { role: Role::Attach, reason }) if reason.as_deref() == Some("upgrade") => {
                        let was_own = {
                            let mut st = state.lock().unwrap();
                            let was_own = st.role == Role::Own;
                            st.role = Role::Attach;
                            st.transient = None;
                            st.fallback_size = None;
                            was_own
                        };
                        if was_own {
                            queue_notice(format!("g3d: {name}: transient lease ended (termd upgrading)"));
                        }
                    }
                    Ok(Event::Role { role: Role::Attach, .. })
                        if {
                            let st = state.lock().unwrap();
                            st.role == Role::Own && !st.detaching && st.pending_detach.is_none()
                        } =>
                    {
                        leave(&format!("[another client took {name}; attach again]"), EXIT_DEMOTED);
                    }
                    _ => {}
                },
                _ => {}
            }
            if let Err(e) = write_attached_stdout(&STDOUT_GATE, &LEAVING_STDOUT, &mut out, &buf) {
                leave(&format!("g3d: stdout: {e}"), 1);
            }
        }
    });

    // Input: stdin → INPUT, minus the detach chord (the key twice). Keeps reading stdin while a
    // clean detach waits for its reply so a second detach chord or stdin EOF aborts the wait.
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 4096];
    let mut armed = false;
    loop {
        let n = match stdin.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => match begin_detach(id, writer, state, true) {
                DetachStart::Done { msg, code } => leave(&msg, code),
                DetachStart::Wait { kind, rx } => finish_detach_wait(id, kind, rx),
                DetachStart::AlreadyDetaching(kind) => abort_detach_wait(id, kind),
            },
            Ok(n) => n,
        };
        let mut send = Vec::with_capacity(n + 1);
        for &b in &buf[..n] {
            if armed {
                armed = false;
                if b == detach {
                    match begin_detach(id, writer, state, true) {
                        DetachStart::Done { msg, code } => leave(&msg, code),
                        DetachStart::Wait { kind, rx } => {
                            let wait_id = id.to_owned();
                            std::thread::spawn(move || finish_detach_wait(&wait_id, kind, rx));
                        }
                        DetachStart::AlreadyDetaching(kind) => abort_detach_wait(id, kind),
                    }
                    continue;
                }
                send.push(detach);
            }
            if b == detach {
                armed = true;
            } else {
                send.push(b);
            }
        }
        if opts.role == Role::Watch {
            if send.contains(&0x03) {
                leave(&format!("[stopped watching {id}]"), 0);
            }
            continue;
        }
        if !send.is_empty() {
            // Hold `state -> writer` so keys typed during detach or reconnect are dropped cleanly.
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.detaching && st.connected {
                let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
                if w.0 == st.conn_id {
                    let _ = w.1.write_all(&frame::encode(ty::INPUT, st.handle, &send));
                }
            }
        }
    }
}

/// Waits up to 15 s for a brain of `instance` newer than `generation` to answer. Nothing listening
/// means the namespace ended meanwhile: its holder keeps its socket across a brain's restart and
/// its own re-exec.
fn try_wait_brain(target: &Target, instance: Option<&str>, generation: u64) -> Result<Client, String> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        let step = left.max(Duration::from_millis(50));
        match start::connect_timeout(target, "g3d", step) {
            Ok(c) if c.welcome.generation.unwrap_or(0) > generation => {
                if instance.is_some() && c.welcome.instance.as_deref() != instance {
                    return Err("a different namespace answered: the old one ended during the upgrade".into());
                }
                return Ok(c);
            }
            Ok(_) => {}
            Err(e) if start::not_running(&e) => {
                return Err(format!("the namespace ended meanwhile: nothing listens at {}", target.socket().display()));
            }
            Err(e) if std::time::Instant::now() >= until => return Err(format!("no new brain answered: {e}")),
            Err(_) => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn wait_brain(target: &Target, instance: Option<&str>, generation: u64) -> Client {
    try_wait_brain(target, instance, generation).unwrap_or_else(|e| die(e))
}

/// `g3d upgrade --holder --rescue`: re-execs a holder whose brain is not serving into the binary
/// on disk by sending `SIGUSR1`, after verifying the socket directory, peer UID, and
/// `<socket>.holder`'s `fcntl` lock advertisement.
fn rescue_holder(target: &Target) {
    const RESCUE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
    // Only proceed to signal on BRAIN_FAILED from a verified peer or a full-backlog / WELCOME
    // timeout on a verified directory/socket. Any other error fails loudly without touching
    // .lock/.holder or signaling any pid.
    let why = match start::probe_rescue(target, "g3d", RESCUE_PROBE_TIMEOUT) {
        Probe::Connected(c) => die(format!(
            "brain generation {} (pid {}) is serving; use `g3d upgrade --holder` for an exact handoff",
            c.welcome.generation.unwrap_or(0),
            c.welcome.pid.unwrap_or(0)
        )),
        Probe::NotRunning(_) => die(format!("no daemon at {} (g3d new <id> starts one)", target.socket().display())),
        Probe::BrainFailed(e) => format!("{e}"),
        Probe::Unanswered(why) => why,
        Probe::Error(e) => die(format!("{}: {e}", target.socket().display())),
    };
    let info = start::signal_holder_rescue(&target.socket()).unwrap_or_else(|err| {
        die(format!(
            "holder cannot be rescued via signal: {err} (sending SIGUSR1 to an older holder would end every terminal)"
        ))
    });
    eprintln!("g3d: no brain is serving ({why}); sent SIGUSR1 to holder pid {} to re-exec in place", info.pid);
    let mut c = wait_brain(target, info.instance.as_deref(), 0);
    let st = c.request::<StatusReply>(Op::Status).map(|s| s.status).unwrap_or_else(|e| die(e));
    let h = &st.daemon.holder;
    if h.upgrades <= info.upgrades {
        let why = st.errors.iter().find(|e| e.code == "upgrade_failed").map_or("see the log", |e| e.message.as_str());
        die(format!("the holder did not re-exec (upgrades stayed at {}): {why}", h.upgrades));
    }
    println!(
        "rescued the holder: pid {} now {} (hold {}.{}, was {}); brain generation {} (pid {}); terminals restored from saved screens",
        h.pid,
        h.version,
        h.hold[0],
        h.hold[1],
        info.version,
        c.welcome.generation.unwrap_or(0),
        c.welcome.pid.unwrap_or(0)
    );
}

/// `g3d upgrade`: the brain hands every terminal to a new one at an exact cut (DESIGN.md,
/// "Screens after an upgrade"). A failed brain is retried instead: SIGHUP to the holder.
fn validate_upgrade_all_args(has_ns: bool, has_socket: bool, has_fd: bool) -> Result<(), &'static str> {
    if has_ns || has_socket || has_fd {
        return Err("g3d upgrade --all cannot be combined with --ns, --socket, or --fd");
    }
    Ok(())
}

enum UpgradeError {
    NotRunning(String),
    Failed(String),
}

impl UpgradeError {
    fn message(self) -> String {
        match self {
            Self::NotRunning(m) | Self::Failed(m) => m,
        }
    }
}

const UPGRADE_ALL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const UPGRADE_ALL_IO_TIMEOUT: Duration = Duration::from_secs(30);

fn upgrade_all(binary: Option<PathBuf>, holder: bool) {
    let binary = binary.map(|b| std::fs::canonicalize(&b).unwrap_or_else(|e| die(format!("{}: {e}", b.display()))));
    let dir = g3d::paths::socket_dir();
    let sockets = g3d::paths::discover_sockets(&dir)
        .unwrap_or_else(|e| die(format!("cannot read socket dir {}: {e}", dir.display())));
    if sockets.is_empty() {
        println!("no running daemons in {}", dir.display());
        return;
    }
    let mut failures = 0usize;
    for sock in sockets {
        let name = sock.file_name().map_or_else(|| sock.display().to_string(), |n| n.to_string_lossy().into_owned());
        match try_upgrade(&Target::Socket(sock), binary.clone(), holder, Some(UPGRADE_ALL_PROBE_TIMEOUT)) {
            Ok(msg) => println!("{name}: {msg}"),
            Err(UpgradeError::NotRunning(_)) => println!("{name}: skipped (not listening)"),
            Err(UpgradeError::Failed(msg)) => {
                eprintln!("g3d: {name}: {msg}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        std::process::exit(1);
    }
}

fn upgrade(target: &Target, binary: Option<PathBuf>, holder: bool, rescue: bool) {
    if rescue {
        rescue_holder(target);
        return;
    }
    let binary = binary.map(|b| std::fs::canonicalize(&b).unwrap_or_else(|e| die(format!("{}: {e}", b.display()))));
    match try_upgrade(target, binary, holder, None) {
        Ok(msg) => println!("{msg}"),
        Err(e) => die(e.message()),
    }
}

fn retry_failed_brain(target: &Target, err: &str) -> Result<String, UpgradeError> {
    let lock = format!("{}.lock", target.socket().display());
    let pid: i32 = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| UpgradeError::Failed(format!("the brain is failed and {lock} names no holder pid")))?;
    eprintln!(
        "g3d: {}: the brain is failed ({err}); retrying it now (SIGHUP to holder pid {pid})",
        target.socket().display()
    );
    let raw_pid = rustix::process::Pid::from_raw(pid).ok_or_else(|| UpgradeError::Failed("bad pid".into()))?;
    let _ = rustix::process::kill_process(raw_pid, rustix::process::Signal::HUP);
    let c = try_wait_brain(target, None, 0).map_err(UpgradeError::Failed)?;
    Ok(format!("brain generation {} (pid {}) serves", c.welcome.generation.unwrap_or(0), c.welcome.pid.unwrap_or(0)))
}

fn try_upgrade(
    target: &Target,
    binary: Option<PathBuf>,
    holder: bool,
    probe_timeout: Option<Duration>,
) -> Result<String, UpgradeError> {
    let mut c = if holder {
        let timeout = probe_timeout.unwrap_or(Duration::from_secs(15));
        match start::probe(target, "g3d", timeout) {
            Probe::Connected(c) => *c,
            Probe::BrainFailed(e) => {
                return Err(UpgradeError::Failed(match start::check_holder_rescue(&target.socket()) {
                    Ok(info) => format!(
                        "no brain is serving ({e}); holder pid {} advertises rescue re-exec: \
                         run `g3d upgrade --holder --rescue` (terminals restore from their saved screens)",
                        info.pid
                    ),
                    Err(why) => {
                        format!("no brain is serving ({e}); this holder cannot re-exec without a running brain ({why})")
                    }
                }));
            }
            Probe::Unanswered(reason) => {
                return Err(UpgradeError::Failed(match start::check_holder_rescue(&target.socket()) {
                    Ok(info) => format!(
                        "{reason} (the brain may be busy starting or wedged; check the log); \
                         if it is stuck, holder pid {} advertises rescue re-exec: `g3d upgrade --holder --rescue` \
                         (terminals restore from their saved screens)",
                        info.pid
                    ),
                    Err(why) => format!("{reason}; this holder cannot re-exec without a running brain ({why})"),
                }));
            }
            Probe::NotRunning(e) => {
                return Err(UpgradeError::NotRunning(format!("{}: {e}", target.socket().display())));
            }
            Probe::Error(e) => return Err(UpgradeError::Failed(format!("{}: {e}", target.socket().display()))),
        }
    } else if let Some(timeout) = probe_timeout {
        match start::probe(target, "g3d", timeout) {
            Probe::Connected(c) => *c,
            Probe::BrainFailed(e) => return retry_failed_brain(target, &e.to_string()),
            Probe::Unanswered(reason) => return Err(UpgradeError::Failed(reason)),
            Probe::NotRunning(e) => {
                return Err(UpgradeError::NotRunning(format!("{}: {e}", target.socket().display())));
            }
            Probe::Error(e) => return Err(UpgradeError::Failed(format!("{}: {e}", target.socket().display()))),
        }
    } else {
        match start::connect(target, "g3d") {
            Ok(c) => c,
            Err(e) if e.code() == Some(code::BRAIN_FAILED) => return retry_failed_brain(target, &e.to_string()),
            Err(e) if start::not_running(&e) => {
                return Err(UpgradeError::NotRunning(format!("{}: {e}", target.socket().display())));
            }
            Err(e) => return Err(UpgradeError::Failed(format!("{}: {e}", target.socket().display()))),
        }
    };
    if probe_timeout.is_some() {
        let _ = c.set_read_timeout(Some(UPGRADE_ALL_IO_TIMEOUT));
    }
    if !c.welcome.features.iter().any(|f| f == "upgrade") {
        return Err(UpgradeError::Failed(format!(
            "{} cannot upgrade itself (no feature `upgrade`); stop it and start the new one",
            c.welcome.daemon
        )));
    }
    let instance = c.welcome.instance.clone();
    let before = holder
        .then(|| c.request::<StatusReply>(Op::Status).map(|s| s.status.daemon.holder))
        .transpose()
        .map_err(|e| UpgradeError::Failed(e.to_string()))?;
    let r: UpgradeReply = c
        .request(Op::Upgrade(Upgrade {
            binary: binary.map(|b| b.display().to_string()),
            holder: holder.then_some(true),
        }))
        .map_err(|e| UpgradeError::Failed(e.to_string()))?;
    loop {
        match c.next_frame() {
            Ok(f) if f.ty == ty::EVENT && f.stream == 0 => {
                if let Ok(Event::UpgradeFailed { message }) = serde_json::from_slice(&f.payload) {
                    return Err(UpgradeError::Failed(format!(
                        "upgrade failed; the running brain carries on: {message}"
                    )));
                }
            }
            Ok(_) => {}
            Err(e) if e.code() == Some(code::RESTART) => break,
            Err(e) => {
                return Err(UpgradeError::Failed(format!("the daemon went away during the upgrade: {e}")));
            }
        }
    }
    // The old brain lets its connections drain before it exits: this one goes now.
    drop(c);
    let mut c = try_wait_brain(target, instance.as_deref(), r.generation).map_err(UpgradeError::Failed)?;
    if let Some(before) = before {
        let st =
            c.request::<StatusReply>(Op::Status).map(|s| s.status).map_err(|e| UpgradeError::Failed(e.to_string()))?;
        let h = &st.daemon.holder;
        if h.upgrades <= before.upgrades {
            let why =
                st.errors.iter().find(|e| e.code == "upgrade_failed").map_or("see the log", |e| e.message.as_str());
            return Err(UpgradeError::Failed(format!(
                "the holder did not re-exec (a brain of its own took the terminals back): {why}"
            )));
        }
        return Ok(format!(
            "upgraded the holder: pid {} now {} (hold {}.{}, was {}); brain generation {} (pid {}); every terminal carried over",
            h.pid,
            h.version,
            h.hold[0],
            h.hold[1],
            before.version,
            c.welcome.generation.unwrap_or(0),
            c.welcome.pid.unwrap_or(0)
        ));
    }
    Ok(format!(
        "upgraded: {} brain generation {} (pid {}); every terminal carried over",
        c.welcome.daemon,
        c.welcome.generation.unwrap_or(0),
        c.welcome.pid.unwrap_or(0)
    ))
}

/// `g3d status`: the daemon's status document, rendered (or as JSON). With `--follow`, each
/// document the daemon pushes replaces the last on a terminal (appended when piped); a restart of
/// termd's engine is ridden (PROTOCOL.md "Restarts"), and the namespace leaving ends it.
fn status(src: &Source, json: bool, follow: bool, interval: Option<u64>, window: Duration) {
    let tty = termios::isatty(std::io::stdout());
    let color = tty && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let style = if color { g3d::render::Style::SGR } else { g3d::render::Style::PLAIN };
    let show = |doc: &Status| {
        let mut o = std::io::stdout().lock();
        let text = if json {
            let mut s = serde_json::to_string(doc).expect("status serializes");
            s.push('\n');
            s
        } else if follow && tty {
            // Home, draw, then clear what the last one left below (no flash between documents).
            format!("\x1b[H{}\x1b[J", g3d::render::status(doc, style).replace('\n', "\x1b[K\n"))
        } else if follow {
            format!("{}\n", g3d::render::status(doc, style))
        } else {
            g3d::render::status(doc, style)
        };
        if o.write_all(text.as_bytes()).and_then(|_| o.flush()).is_err() {
            std::process::exit(0);
        }
    };
    let mut c = connect_source(src, follow, follow && json);
    if !c.welcome.features.iter().any(|f| f == "status") {
        die(format!("{} has no status document (no feature `status`); g3d ls lists its terminals", c.welcome.daemon));
    }
    if !follow {
        let r: StatusReply = c.request(Op::Status).unwrap_or_else(|e| req_err(src, e));
        show(&r.status);
        return;
    }
    if tty && !json {
        print!("\x1b[H\x1b[2J");
    }
    let mut instance = c.welcome.instance.clone();
    loop {
        match c.request::<StatusFollowReply>(Op::StatusFollow(StatusFollow { interval_ms: interval })) {
            Ok(_) => {}
            Err(e) if e.code() == Some(code::EXITING) => {
                if !json {
                    eprintln!("g3d: {e}");
                }
                return;
            }
            Err(e) => match src {
                Source::Fd(fd) => exit_fd_err(*fd, &e, true, json, FdPhase::PreLive),
                Source::Target(_) => die(e),
            },
        }
        let why = loop {
            match c.next_frame() {
                Ok(f) if f.ty == ty::EVENT && f.stream == 0 => {
                    if let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload) {
                        show(&doc);
                        if doc.daemon.exiting {
                            if !json {
                                eprintln!("g3d: the namespace left{}", g3d::render::left_why(&doc.daemon));
                            }
                            return;
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        // The engine restarted (or the connection dropped): ride it, as every client does.
        if why.code() == Some(code::EXITING) {
            if !json {
                eprintln!("g3d: {why}");
            }
            return;
        }
        let target = match src {
            Source::Target(target) => target,
            Source::Fd(fd) => exit_fd_err(*fd, &why, true, json, FdPhase::Live),
        };
        let planned = why.code() == Some(code::RESTART);
        if !json {
            eprintln!("g3d: {why}; reconnecting");
        }
        c = match start::reconnect(target, "g3d", planned, instance.as_deref(), window) {
            Reconnect::Connected(c) => *c,
            Reconnect::Exiting(e) => {
                if !json {
                    eprintln!("g3d: {e}");
                }
                return;
            }
            Reconnect::Failed(gone) => die(gone),
        };
        instance = c.welcome.instance.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn make_state(transient: bool, fallback: Option<(u16, u16)>) -> AttachState {
        AttachState {
            conn_id: 1,
            handle: 7,
            connected: true,
            output_dead: false,
            role: Role::Own,
            transient: transient.then(|| TransientLease { generation: Some(1), token: Some("tok-1".into()) }),
            fallback_size: fallback,
            detaching: false,
            pending_detach: None,
            detach_result: None,
        }
    }

    /// Item 3: once a 1.8 fallback restore reply has confirmed, a racing second chord, stdin EOF,
    /// second `SIGTERM`, or `SIGHUP` must still exit `0`; conversely, an unconfirmed 1.8 fallback
    /// `SIGHUP` (sends resize without waiting) must exit `1` with the unconfirmed note.
    #[test]
    fn detach_exit_codes_confirmed_wins_and_unconfirmed_1_8_exits_1() {
        // 1. Reply confirmed BEFORE a racing abort or SIGHUP -> every path exits 0.
        let state = Mutex::new(make_state(false, Some((120, 35))));
        let writer = Mutex::new((1u64, Vec::<u8>::new()));
        let DetachStart::Wait { rx: _rx, .. } = begin_detach("t", &writer, &state, true) else {
            panic!("expected Wait");
        };
        let req = state.lock().unwrap().pending_detach.as_ref().unwrap().req;
        resolve_detach_reply(&state, 1, req, true, None);
        // Racing second chord / stdin EOF / second SIGTERM (`wait_reply = true`):
        match begin_detach("t", &writer, &state, true) {
            DetachStart::Done { code, msg } => {
                assert_eq!(code, 0, "confirmed restore must exit 0 on racing abort: {msg}");
                assert!(msg.contains("[detached from t]"), "{msg}");
            }
            other => panic!("expected Done(0) after confirmed reply, got {:?}", std::mem::discriminant(&other)),
        }
        // Racing SIGHUP (`wait_reply = false`):
        match begin_detach("t", &writer, &state, false) {
            DetachStart::Done { code, .. } => assert_eq!(code, 0, "confirmed restore must exit 0 on racing SIGHUP"),
            _ => panic!("expected Done(0) on racing SIGHUP"),
        }

        // 2. Fresh SIGHUP on 1.8 fallback: writes Resize(120, 35) first and exits 1 (unconfirmed).
        let state = Mutex::new(make_state(false, Some((120, 35))));
        let writer = Mutex::new((1u64, Vec::<u8>::new()));
        match begin_detach("t", &writer, &state, false) {
            DetachStart::Done { code, msg } => {
                assert_eq!(code, 1, "unconfirmed 1.8 SIGHUP must exit 1: {msg}");
                assert!(msg.contains("120x35") && msg.contains("not confirmed"), "{msg}");
            }
            _ => panic!("SIGHUP must never wait"),
        }
        let mut dec = FrameDecoder::default();
        dec.feed(&writer.lock().unwrap().1);
        let f = dec.next_frame().unwrap().expect("1.8 SIGHUP must write resize frame first");
        let sent: Request = serde_json::from_slice(&f.payload).unwrap();
        assert!(matches!(sent.op, Op::Resize(Resize { handle: 7, cols: 120, rows: 35 })));

        // 3. SIGHUP interrupting an in-progress unconfirmed 1.8 detach wait -> exits 1 unconfirmed.
        let state = Mutex::new(make_state(false, Some((120, 35))));
        let writer = Mutex::new((1u64, Vec::<u8>::new()));
        let DetachStart::Wait { .. } = begin_detach("t", &writer, &state, true) else {
            panic!("expected Wait");
        };
        match begin_detach("t", &writer, &state, false) {
            DetachStart::Done { code, msg } => {
                assert_eq!(code, 1, "SIGHUP during unconfirmed 1.8 wait must exit 1: {msg}");
                assert!(msg.contains("120x35") && msg.contains("not confirmed"), "{msg}");
            }
            _ => panic!("SIGHUP must never wait"),
        }
    }

    /// Item 6a: once `leave()` marks stdout as left, the output thread must write nothing more
    /// after `RESET`.
    #[test]
    fn output_does_not_write_after_leave_starts() {
        let gate = Mutex::new(false);
        let leaving = AtomicBool::new(false);
        let mut out = Vec::new();
        write_attached_stdout(&gate, &leaving, &mut out, b"BEFORE").unwrap();
        assert_eq!(out, b"BEFORE");

        leaving.store(true, Ordering::SeqCst);
        *gate.lock().unwrap() = true;
        out.extend_from_slice(RESET);

        write_attached_stdout(&gate, &leaving, &mut out, b"AFTER_RESET").unwrap();
        assert!(out.ends_with(RESET), "output thread wrote bytes after RESET: {:?}", String::from_utf8_lossy(&out));
    }

    /// Output thread ending during a detach (by normal return OR by panic) must always take
    /// `pending_detach` via `OutputExitGuard` and wake `rx.recv()` immediately, and any detach
    /// started after the output thread has ended must return `Done` immediately.
    #[test]
    fn output_exit_guard_wakes_pending_detach_on_return_and_panic() {
        for (transient, fallback, do_panic) in
            [(true, None, false), (true, None, true), (false, Some((120, 35)), false), (false, Some((120, 35)), true)]
        {
            let state = Arc::new(Mutex::new(make_state(transient, fallback)));
            let writer = Mutex::new((1u64, Vec::<u8>::new()));
            let DetachStart::Wait { rx, .. } = begin_detach("t", &writer, &state, true) else {
                panic!("expected DetachStart::Wait");
            };
            let st_out = Arc::clone(&state);
            let h = std::thread::spawn(move || {
                let _guard = OutputExitGuard(&st_out);
                if do_panic {
                    panic!("simulated output-thread panic during detach");
                }
                // Early return without manually resolving `pending_detach`.
            });
            let _ = h.join();

            let outcome =
                rx.recv_timeout(Duration::from_secs(2)).expect("pending_detach hung after output thread exit");
            if transient {
                assert_eq!(outcome, DetachOutcome::Clean);
            } else {
                match outcome {
                    DetachOutcome::RestoreFailed(why) => {
                        assert!(why.contains("120x35") && why.contains("output thread ended"), "unexpected: {why}");
                    }
                    other => panic!("expected RestoreFailed, got {other:?}"),
                }
            }
            let st = state.lock().unwrap();
            assert!(st.output_dead);
            assert!(!st.connected);
            assert!(st.pending_detach.is_none());
        }

        // Output thread already dead BEFORE detach starts: never waits on `rx.recv()`.
        for (transient, fallback, want_code) in [(true, None, 0), (false, Some((120, 35)), 1)] {
            let state = Mutex::new(make_state(transient, fallback));
            let writer = Mutex::new((1u64, Vec::<u8>::new()));
            {
                let _guard = OutputExitGuard(&state);
            }
            match begin_detach("t", &writer, &state, true) {
                DetachStart::Done { code, .. } => assert_eq!(code, want_code),
                _ => panic!("detach after dead output thread must not block waiting for a reply"),
            }
        }
    }

    /// `SIGWINCH` resize and `begin_detach` both hold `state` before `writer`, so a window resize
    /// can never land on the wire after a 1.8 fallback restore `Resize(120, 35)`.
    #[test]
    fn sigwinch_resize_cannot_interleave_after_clean_detach_fallback_resize() {
        struct GateWriter {
            buf: Vec<u8>,
            /// When set, signals `entered` on the first `write_all` and waits on `release`.
            gate: Option<(Arc<Barrier>, Arc<Barrier>)>,
        }
        impl Write for GateWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if let Some((entered, release)) = self.gate.take() {
                    entered.wait();
                    release.wait();
                }
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let decode_resizes = |bytes: &[u8]| -> Vec<(u16, u16)> {
            let mut dec = FrameDecoder::default();
            dec.feed(bytes);
            let mut out = Vec::new();
            while let Some(f) = dec.next_frame().unwrap() {
                let req: Request = serde_json::from_slice(&f.payload).unwrap();
                if let Op::Resize(Resize { cols, rows, .. }) = req.op {
                    out.push((cols, rows));
                }
            }
            out
        };

        // `send_sigwinch_resize` enters first and pauses inside `write_all`: `state.try_lock()`
        // MUST fail (`WouldBlock`) proving `state` stays held across the `writer` write (so no
        // SIGWINCH resize can interleave after `begin_detach`), and a concurrent `begin_detach`
        // waits on `state` so (50, 30) lands strictly BEFORE the fallback restore (120, 35).
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let state = Arc::new(Mutex::new(make_state(false, Some((120, 35)))));
        let writer = Arc::new(Mutex::new((
            1u64,
            GateWriter { buf: Vec::new(), gate: Some((Arc::clone(&entered), Arc::clone(&release))) },
        )));
        let st_s = Arc::clone(&state);
        let w_s = Arc::clone(&writer);
        let t_sig = std::thread::spawn(move || send_sigwinch_resize(&w_s, &st_s, 50, 30));
        entered.wait();
        assert!(
            matches!(state.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
            "send_sigwinch_resize must hold `state` across `writer.write_all`"
        );
        let st_d = Arc::clone(&state);
        let w_d = Arc::clone(&writer);
        let t_det = std::thread::spawn(move || {
            assert!(matches!(begin_detach("t", &w_d, &st_d, true), DetachStart::Wait { .. }));
        });
        release.wait();
        assert!(t_sig.join().unwrap());
        t_det.join().unwrap();
        assert_eq!(decode_resizes(&writer.lock().unwrap().1.buf), vec![(50, 30), (120, 35)]);
    }

    const PANIC_CHILD_ENV: &str = "G3D_UNIT_PANIC_CHILD_MODE";

    /// Helper invoked only as a child process on a real PTY by
    /// [`panic_hook_and_output_thread_panic_restore_raw_tty`].
    #[test]
    fn panic_hook_child_helper() {
        let Ok(mode) = std::env::var(PANIC_CHILD_ENV) else {
            return;
        };
        let saved = termios::tcgetattr(std::io::stdin()).unwrap();
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(std::io::stdin(), OptionalActions::Flush, &raw).unwrap();
        *SAVED.lock().unwrap() = Some(saved);
        queue_notice("g3d: t: transient lease ended (queued notice)".into());
        install_attach_panic_hook();

        match mode.as_str() {
            "direct" => panic!("boom-in-raw-mode"),
            "bg-panic-while-reading-stdin" => {
                std::thread::spawn(|| {
                    panic!("bg-thread-boom");
                });
                // Simulate main thread blocked reading stdin: the panic hook MUST end the process
                // with exit code 101 rather than leaving it alive in cooked mode.
                let mut buf = [0u8; 64];
                let _ = std::io::stdin().read(&mut buf);
                std::process::exit(0);
            }
            "detach-return-1.8" | "detach-return-1.9" => {
                let transient = mode == "detach-return-1.9";
                let fallback = (!transient).then_some((120, 35));
                let state: &'static Mutex<AttachState> =
                    Box::leak(Box::new(Mutex::new(make_state(transient, fallback))));
                let writer = Mutex::new((1u64, Vec::<u8>::new()));
                let DetachStart::Wait { kind, rx } = begin_detach("t", &writer, state, true) else {
                    panic!("expected Wait");
                };
                std::thread::spawn(move || {
                    let _guard = OutputExitGuard(state);
                    // Early return without resolving pending_detach.
                });
                finish_detach_wait("t", kind, rx);
            }
            other => panic!("unknown mode {other}"),
        }
    }

    /// Runs `panic_hook_child_helper` on a real raw-mode PTY (event-driven `poll(2)`, no sleeps)
    /// and verifies:
    /// 1. Direct panic restores cooked mode (`ICANON | ECHO`), emits `RESET`, prints queued
    ///    notices BEFORE chaining to the default panic hook, and exits `101`.
    /// 2. Background-thread panic while the main thread is blocked reading stdin exits `101`
    ///    immediately (never leaving the process alive), restores cooked mode, emits `RESET`, and
    ///    prints queued notices + panic message.
    /// 3. Output-thread early exit during clean detach (1.8 and 1.9) wakes `rx.recv()` immediately
    ///    via `OutputExitGuard`, restores cooked mode, and exits `1` (1.8) or `0` (1.9).
    #[test]
    fn panic_hook_and_output_thread_panic_restore_raw_tty() {
        use rustix::fd::{AsFd, BorrowedFd};
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        use rustix::termios::LocalModes;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let run_on_pty = |mode: &str| -> (Option<i32>, Vec<u8>, LocalModes) {
            let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
            rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
            grantpt(&master).unwrap();
            unlockpt(&master).unwrap();
            let name = ptsname(&master, Vec::new()).unwrap();
            let slave = rustix::fs::open(
                name.as_c_str(),
                rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "tests::panic_hook_child_helper", "--nocapture"])
                .env(PANIC_CHILD_ENV, mode)
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            unsafe {
                cmd.pre_exec(|| {
                    rustix::process::setsid()?;
                    rustix::process::ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                    Ok(())
                });
            }
            let mut child = cmd.spawn().unwrap();
            drop(cmd);
            rustix::fs::fcntl_setfl(master.as_fd(), rustix::fs::OFlags::NONBLOCK).unwrap();

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut seen = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!left.is_zero(), "child ({mode}) hung; seen: {:?}", String::from_utf8_lossy(&seen));
                let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    panic!("poll: {}", std::io::Error::last_os_error());
                }
                assert!(rc > 0, "child ({mode}) hung; seen: {:?}", String::from_utf8_lossy(&seen));
                match rustix::io::read(&master, &mut buf) {
                    Ok(0) | Err(rustix::io::Errno::IO) => break,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                    Err(rustix::io::Errno::AGAIN)
                        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 =>
                    {
                        break;
                    }
                    Err(rustix::io::Errno::AGAIN) => {}
                    Err(e) => panic!("read master: {e}"),
                }
            }
            let status = child.wait().unwrap();
            let modes = termios::tcgetattr(&master).unwrap().local_modes;
            (status.code(), seen, modes)
        };

        // 1. Direct panic while in raw mode -> exits 101, cooked mode restored, notice before panic.
        let (code, seen, modes) = run_on_pty("direct");
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(code, Some(EXIT_PANIC), "panic must exit 101: {text:?}");
        assert!(
            modes.contains(LocalModes::ICANON | LocalModes::ECHO),
            "tty must be restored to cooked mode: {modes:?}"
        );
        assert!(seen.windows(RESET.len()).any(|w| w == RESET), "RESET must be written on panic");
        let notice_pos = text.find("transient lease ended (queued notice)").expect("queued notice missing");
        let panic_pos = text.find("boom-in-raw-mode").expect("default panic hook output missing");
        assert!(notice_pos < panic_pos, "queued notice must print before default panic hook:\n{text}");

        // 2. Background-thread panic while main thread is blocked reading stdin -> exits 101
        //    immediately (must NOT leave the process alive waiting on stdin!).
        let (code, seen, modes) = run_on_pty("bg-panic-while-reading-stdin");
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(code, Some(EXIT_PANIC), "background-thread panic must exit 101: {text:?}");
        assert!(
            modes.contains(LocalModes::ICANON | LocalModes::ECHO),
            "tty must be restored to cooked mode: {modes:?}"
        );
        assert!(seen.windows(RESET.len()).any(|w| w == RESET), "RESET must be written on background panic");
        assert!(text.contains("transient lease ended (queued notice)"), "queued notice missing: {text:?}");
        assert!(text.contains("bg-thread-boom"), "default panic hook output missing: {text:?}");

        // 3. Output-thread early exit during 1.8 fallback clean detach: exits 1, no hang, tty restored.
        let (code, seen, modes) = run_on_pty("detach-return-1.8");
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(code, Some(1), "1.8 output-thread exit during detach must exit 1: {text:?}");
        assert!(
            modes.contains(LocalModes::ICANON | LocalModes::ECHO),
            "tty must be restored to cooked mode: {modes:?}"
        );
        assert!(text.contains("transient lease ended (queued notice)"), "queued notice missing: {text:?}");
        assert!(text.contains("output thread ended"), "restore-failed message missing: {text:?}");

        // 4. Output-thread early exit during 1.9 transient clean detach: exits 0, no hang, tty restored.
        let (code, seen, modes) = run_on_pty("detach-return-1.9");
        let text = String::from_utf8_lossy(&seen);
        assert_eq!(code, Some(0), "1.9 output-thread exit during detach must exit 0: {text:?}");
        assert!(
            modes.contains(LocalModes::ICANON | LocalModes::ECHO),
            "tty must be restored to cooked mode: {modes:?}"
        );
        assert!(text.contains("[detached from t]"), "detach notice missing: {text:?}");
    }

    #[test]
    fn cli_command_and_upgrade_all_flags_are_well_formed() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();

        let parsed = Cli::try_parse_from(["g3d", "upgrade", "--all", "--binary", "/tmp/g3d-termd"]).unwrap();
        assert!(validate_upgrade_all_args(parsed.ns.is_some(), parsed.socket.is_some(), parsed.fd.is_some()).is_ok());
        assert!(matches!(parsed.cmd, Cmd::Upgrade { all: true, binary: Some(_), holder: false, rescue: false }));

        // Post-subcommand conflicts are rejected directly by clap.
        assert!(Cli::try_parse_from(["g3d", "upgrade", "--all", "--ns", "agents"]).is_err());
        assert!(Cli::try_parse_from(["g3d", "upgrade", "--all", "--socket", "/tmp/a.sock"]).is_err());
        assert!(Cli::try_parse_from(["g3d", "upgrade", "--all", "--holder", "--rescue"]).is_err());

        // Pre-subcommand global flags bypass clap subcommand conflict checks and are rejected by
        // `validate_upgrade_all_args`.
        let pre_ns = Cli::try_parse_from(["g3d", "--ns", "agents", "upgrade", "--all"]).unwrap();
        assert!(validate_upgrade_all_args(pre_ns.ns.is_some(), pre_ns.socket.is_some(), pre_ns.fd.is_some()).is_err());
        let pre_sock = Cli::try_parse_from(["g3d", "--socket", "/tmp/a.sock", "upgrade", "--all"]).unwrap();
        assert!(
            validate_upgrade_all_args(pre_sock.ns.is_some(), pre_sock.socket.is_some(), pre_sock.fd.is_some()).is_err()
        );
        let pre_fd = Cli::try_parse_from(["g3d", "--fd", "3", "upgrade", "--all"]).unwrap();
        assert!(validate_upgrade_all_args(pre_fd.ns.is_some(), pre_fd.socket.is_some(), pre_fd.fd.is_some()).is_err());
    }
}
