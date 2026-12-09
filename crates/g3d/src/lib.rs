//! The Rust side of a termd client: where a namespace's socket lives, a blocking client
//! that speaks docs/PROTOCOL.md, and starting the daemon when none is running.
//! `g3d` (the binary) is built on it; so are the daemon's own tests.

pub mod chord;
pub mod client;
pub mod env;
pub mod paths;
pub mod render;
pub mod start;

pub use client::{Client, ClientError, Probe, SetEvent};

/// Exit status when `g3d --fd` loses the connection after reaching Live
/// (`attach`/`watch`: after `WELCOME` and `subscribe` ok; `status --follow`:
/// after `WELCOME` and `status_follow` ok) due to `ERROR restart` or an abrupt
/// stream drop (EOF, reset, or broken pipe). Matches BSD `<sysexits.h>` `EX_TEMPFAIL`.
pub const EXIT_RECONNECT: i32 = 75;

/// Exit status when `g3d --fd` fails before reaching Live (during `HELLO`/`WELCOME`,
/// pre-subscribe `list`, `subscribe`, `status_follow`, or any one-shot `--fd` request)
/// due to `ERROR restart` or an abrupt stream drop (EOF, reset, or broken pipe).
/// Matches BSD `<sysexits.h>` `EX_PROTOCOL`.
pub const EXIT_RECONNECT_PRE_LIVE: i32 = 76;

/// Client capability token: `g3d --fd <N>` pre-connected stream support.
pub const CAP_FD: &str = "fd";
/// Client capability token: `g3d --fd` distinguishes post-Live (`75`) from pre-Live (`76`) exits.
pub const CAP_FD_LIVE_EXIT: &str = "fd_live_exit";
/// Client capability token: `g3d attach --take --if-vacant`.
pub const CAP_IF_VACANT: &str = "if_vacant";
/// Client capability token: `g3d attach --take --restore`.
pub const CAP_RESTORE: &str = "restore";

/// Sorted list of all client capabilities advertised by `g3d capabilities`.
pub const CLIENT_CAPABILITIES: &[&str] = &[CAP_FD, CAP_FD_LIVE_EXIT, CAP_IF_VACANT, CAP_RESTORE];

/// Structured output of `g3d capabilities --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClientCapabilities {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub proto: [u32; 2],
    pub capabilities: Vec<String>,
}

impl ClientCapabilities {
    /// Capabilities of this `g3d` build.
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            proto: g3d_wire::PROTO,
            capabilities: CLIENT_CAPABILITIES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// Returns true if `cap` is advertised in `self.capabilities`.
    pub fn has(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}
