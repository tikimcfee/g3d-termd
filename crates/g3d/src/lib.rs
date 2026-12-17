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
/// Client capability token: `g3d rename` and `g3d new --label` (protocol 1.13 terminal labels).
pub const CAP_RENAME: &str = "rename";
/// Client capability token: `g3d attach --take --restore`.
pub const CAP_RESTORE: &str = "restore";

/// Sorted list of all client capabilities advertised by `g3d capabilities`.
pub const CLIENT_CAPABILITIES: &[&str] = &[CAP_FD, CAP_FD_LIVE_EXIT, CAP_IF_VACANT, CAP_RENAME, CAP_RESTORE];

/// Full canonical VCS revision recorded at build time (40-hex for git), or `""`
/// when built outside a checkout.
pub const BUILD_REVISION: &str = env!("G3D_BUILD_REVISION");

/// True when this binary was built from a checkout with uncommitted changes.
pub const LOCAL_CHANGES: bool = matches!(env!("G3D_BUILD_LOCAL_CHANGES").as_bytes(), b"true");

/// Human-readable version string (`"<version> <short-rev>[-dirty]"` when a
/// revision was recorded, else `"<version>"`).
pub const DISPLAY_VERSION: &str = env!("G3D_BUILD_DISPLAY_VERSION");

/// Structured build metadata shared by `g3d` and `g3d-termd`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BuildInfo {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub proto: [u32; 2],
    /// Full canonical VCS revision recorded at build time (40-hex for git),
    /// or empty when built outside a checkout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_revision: String,
    /// True when built from a working tree with uncommitted changes.
    #[serde(default)]
    pub local_changes: bool,
}

impl BuildInfo {
    /// Build metadata for this binary.
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            proto: g3d_wire::PROTO,
            build_revision: BUILD_REVISION.to_owned(),
            local_changes: LOCAL_CHANGES,
        }
    }

    /// Formats `<version> <short-rev>[-dirty]`, or `<version>` when no VCS
    /// revision was recorded.
    pub fn display_version(&self) -> String {
        if self.build_revision.is_empty() {
            return self.version.clone();
        }
        let short: String = self.build_revision.chars().take(7).collect();
        if self.local_changes { format!("{} {short}-dirty", self.version) } else { format!("{} {short}", self.version) }
    }
}

/// Structured output of `g3d capabilities --json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClientCapabilities {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub proto: [u32; 2],
    /// Full canonical VCS revision recorded at build time (40-hex for git),
    /// or empty when built outside a checkout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build_revision: String,
    /// True when this binary was built from a working tree with uncommitted changes.
    #[serde(default)]
    pub local_changes: bool,
    pub capabilities: Vec<String>,
}

impl ClientCapabilities {
    /// Capabilities of this `g3d` build.
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            proto: g3d_wire::PROTO,
            build_revision: BUILD_REVISION.to_owned(),
            local_changes: LOCAL_CHANGES,
            capabilities: CLIENT_CAPABILITIES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// Returns true if `cap` is advertised in `self.capabilities`.
    pub fn has(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_info_display_version_formats_clean_dirty_and_untracked() {
        let clean = BuildInfo {
            version: "0.1.0".into(),
            proto: g3d_wire::PROTO,
            build_revision: "0123456789abcdef0123456789abcdef01234567".into(),
            local_changes: false,
        };
        assert_eq!(clean.display_version(), "0.1.0 0123456");

        let dirty = BuildInfo { local_changes: true, ..clean.clone() };
        assert_eq!(dirty.display_version(), "0.1.0 0123456-dirty");

        let no_vcs = BuildInfo { build_revision: String::new(), local_changes: false, ..clean };
        assert_eq!(no_vcs.display_version(), "0.1.0");
    }

    #[test]
    fn client_capabilities_backwards_compat_and_build_revision_round_trip() {
        let old: ClientCapabilities =
            serde_json::from_str(r#"{"version":"0.1.0","proto":[1,10],"capabilities":["fd"]}"#).unwrap();
        assert_eq!(old.build_revision, "");
        assert!(!old.local_changes);
        assert!(old.has(CAP_FD));

        // Outside a git checkout, `build_revision` is omitted from JSON and
        // round-trips back to an empty string with `local_changes: false`.
        let no_vcs = ClientCapabilities {
            version: "0.1.0".into(),
            proto: g3d_wire::PROTO,
            build_revision: String::new(),
            local_changes: false,
            capabilities: vec![CAP_FD.into()],
        };
        let no_vcs_val = serde_json::to_value(&no_vcs).unwrap();
        assert!(no_vcs_val.get("build_revision").is_none(), "empty build_revision must be omitted: {no_vcs_val}");
        assert_eq!(no_vcs_val["local_changes"].as_bool(), Some(false));
        let no_vcs_decoded: ClientCapabilities = serde_json::from_value(no_vcs_val).unwrap();
        assert_eq!(no_vcs_decoded, no_vcs);

        let cur = ClientCapabilities::current();
        assert_eq!(cur.build_revision, BUILD_REVISION);
        assert_eq!(cur.local_changes, LOCAL_CHANGES);
        assert_eq!(BuildInfo::current().display_version(), DISPLAY_VERSION);

        let cur_val = serde_json::to_value(&cur).unwrap();
        if cur.build_revision.is_empty() {
            assert!(!cur.local_changes, "no-VCS build must not report local_changes");
            assert_eq!(DISPLAY_VERSION, env!("CARGO_PKG_VERSION"));
            assert!(cur_val.get("build_revision").is_none(), "empty build_revision must be omitted: {cur_val}");
        } else {
            assert_eq!(cur.build_revision.len(), 40, "expected 40-hex git SHA: {:?}", cur.build_revision);
            assert!(cur.build_revision.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(cur_val["build_revision"].as_str(), Some(BUILD_REVISION));
        }
        assert_eq!(cur_val["local_changes"].as_bool(), Some(LOCAL_CHANGES));

        // When running inside a real git checkout, verify `build.rs` actually
        // populated `BUILD_REVISION`; outside git (source tarball), skip.
        let in_git_checkout = std::process::Command::new("git")
            .args(["-C", env!("CARGO_MANIFEST_DIR"), "--no-optional-locks", "rev-parse", "HEAD"])
            .output()
            .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
        if in_git_checkout {
            assert!(!cur.build_revision.is_empty(), "expected build.rs to record BUILD_REVISION inside git checkout");
        }

        let raw = serde_json::to_string(&cur).unwrap();
        let decoded: ClientCapabilities = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, cur);
    }
}
