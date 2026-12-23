//! `g3d-termd --daemon` on Linux: the namespace runs as a transient systemd user service, started
//! by `systemd-run --user` (DESIGN.md, "Process trees"). The service manager is what a per-user
//! daemon that owns processes normally runs under (shpool ships a user unit; Ghostty runs as one
//! and puts each surface in a scope), and it gives termd two things a double fork can't:
//!
//! - **its own cgroup, delegated** (`Delegate=yes`): each terminal's tree is a leaf of it
//!   (g3d-hold's tree.rs), so a close reaches everything a program started, however it forked;
//! - **the holder's death ends the trees**: the holder is the service's main process, so when it
//!   dies (a `SIGKILL` included) the manager stops the unit and ends every process left in its
//!   cgroup (`KillMode=control-group`: `SIGTERM` with `SendSIGHUP=yes`'s `SIGHUP` right after, then
//!   `SIGKILL` after `TimeoutStopSec=`, which is `--kill-grace`): no shell outlives its holder.
//!
//! When there is no user manager to ask (a container, a session without logind, `--cgroups off`),
//! or it doesn't start the unit within `--service-start-timeout-ms`, `--daemon` double-forks as it
//! always has and each terminal's session is its tree.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Daemon-runtime variables forwarded into the transient systemd unit in addition to
/// [`crate::env::SESSION`] (`LANG`, `LC_*`, `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`,
/// `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`, `XDG_SESSION_*`, `XDG_CURRENT_DESKTOP`,
/// `SSH_AUTH_SOCK`, `TMPDIR`) and `termd.toml`'s `[env] pass` minus `[env] drop`.
///
/// Strict allowlist (fail-closed): caller harness, agent, build/test runner, and token/secret
/// variables (`ANTIGRAVITY_*`, `CLAUDE_*`, `NEXTEST_*`, `CARGO_*`, `G3D_TERMD_BIN`, `*_TOKEN`,
/// etc.) are never baked into `/run/user/<uid>/systemd/transient/g3d-termd-*.service`.
const DAEMON_ENV_ALLOW: &[&str] = &[
    // Account & standard runtime paths.
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "LANGUAGE",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    // Daemon's own explicit runtime controls (never G3D_TERMD_BIN / G3D_TERMD_SOCKET /
    // G3D_TERMD_ID / G3D_TERMD_NS).
    "G3D_TERMD_DIR",
    "G3D_TERMD_ENV_SOURCE",
    "G3D_TERMD_CONFIG",
    // Diagnostics.
    "RUST_LOG",
    "RUST_BACKTRACE",
];

/// Defense-in-depth denylist for secret/credential names that must never enter a transient unit
/// file even if they share a prefix with an allowlisted pattern (e.g. `LC_*`, `XDG_SESSION_*`,
/// or a user-configured `termd.toml` `[env] pass`).
fn looks_sensitive(key: &str) -> bool {
    const SUFFIXES: &[&str] = &["_TOKEN", "_SECRET", "_API_KEY", "_PASSWORD", "_COOKIE"];
    SUFFIXES.iter().any(|s| key.ends_with(s)) || key.contains("_CSRF")
}

/// Reports whether caller environment variable `key` should be forwarded via
/// `systemd-run --setenv=<key>`.
///
/// Allows minimal daemon runtime controls ([`DAEMON_ENV_ALLOW`]) plus the configured no-caller
/// session allowlist (`crate::env::SESSION` + `file_env.pass` − `file_env.drop`), always excluding
/// invalid names, [`crate::env::SCRUB`], and [`looks_sensitive`].
pub(crate) fn should_forward_env(key: &str, file_env: &crate::env::FileEnv) -> bool {
    if !g3d_wire::env_name_ok(key) || looks_sensitive(key) {
        return false;
    }
    #[cfg(feature = "test-hooks")]
    if key.starts_with("G3D_TERMD_TEST_") {
        return true;
    }
    if crate::env::any_match(DAEMON_ENV_ALLOW, key) {
        return true;
    }
    file_env.allowed(key) && !crate::env::any_match(crate::env::SCRUB, key)
}

/// Filters caller `(key, value)` environment pairs to the sorted, deduplicated list of variable
/// names to pass via `systemd-run --setenv=<key>`.
pub(crate) fn filter_service_env<I, K, V>(vars: I, file_env: &crate::env::FileEnv) -> Vec<String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
{
    let mut keys: Vec<String> = vars
        .into_iter()
        .filter_map(|(k, _)| {
            let k = k.as_ref().to_str()?;
            should_forward_env(k, file_env).then(|| k.to_owned())
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Parameters describing the transient systemd unit to launch.
pub(crate) struct UnitSpec<'a> {
    pub unit: &'a str,
    pub ns: Option<&'a str>,
    pub socket: &'a Path,
    pub log: &'a Path,
    pub kill_grace: u64,
    pub exe: &'a Path,
}

/// Builds the full `systemd-run` argument vector for [`start`].
pub(crate) fn build_systemd_run_args<I, K, V, A>(
    spec: &UnitSpec<'_>,
    caller_env: I,
    caller_args: A,
    file_env: &crate::env::FileEnv,
) -> Vec<OsString>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    A: IntoIterator<Item = OsString>,
{
    let mut out: Vec<OsString> = [
        "--user",
        "--quiet",
        "--collect",
        "--unit",
        spec.unit,
        &format!(
            "--description=g3d-termd {}",
            spec.ns.map_or_else(|| spec.socket.display().to_string(), |n| format!("namespace {n}"))
        ),
        "--property=Type=exec",
        "--property=Delegate=yes",
        "--property=KillMode=control-group",
        "--property=SendSIGHUP=yes",
        &format!("--property=TimeoutStopSec={}s", spec.kill_grace.max(1)),
        &format!("--property=StandardOutput=append:{}", spec.log.display()),
        &format!("--property=StandardError=append:{}", spec.log.display()),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    // Forward only the allowlisted daemon-runtime, session, and `termd.toml` `[env] pass`
    // variables (DESIGN.md "Environment"): never bake caller harness, test-runner, or
    // secret/token variables into the transient unit.
    for k in filter_service_env(caller_env, file_env) {
        out.push(OsString::from(format!("--setenv={k}")));
    }
    out.push(OsString::from("--"));
    out.push(spec.exe.as_os_str().to_owned());
    let mut it = caller_args.into_iter();
    while let Some(a) = it.next() {
        if a == "--daemon" || a.to_string_lossy().starts_with("--socket=") {
            continue;
        }
        if a == "--socket" {
            it.next();
            continue;
        }
        out.push(a);
    }
    if spec.ns.is_none() {
        out.push(OsString::from("--socket"));
        out.push(spec.socket.as_os_str().to_owned());
    }
    out.push(OsString::from("--systemd-unit"));
    out.push(OsString::from(spec.unit));
    out
}

/// Starts the holder as a transient user service and returns once the manager has started it
/// (`Type=exec`: its binary is running), or why it didn't.
pub fn start(args: &crate::Args, ns: Option<&str>, socket: &Path, log: &Path) -> Result<(), String> {
    let run = ["/usr/bin/systemd-run", "/bin/systemd-run"]
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("PATH")
                .and_then(|p| std::env::split_paths(&p).map(|d| d.join("systemd-run")).find(|c| c.is_file()))
        })
        .ok_or("no systemd-run")?;
    let exe = std::env::current_exe().map_err(|e| format!("its own executable: {e}"))?;
    // The log exists, private, before the manager appends to it.
    if let Some(dir) = log.parent() {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(log)
            .map_err(|e| format!("{}: {e}", log.display()))?;
    }
    let unit = unit_name(ns, socket);
    let config_path = crate::env::resolve_config_path_for_service(
        args.config.as_deref(),
        args.env_source,
        Duration::from_millis(args.env_manager_timeout_ms),
    );
    let file_env = crate::env::read_config_best_effort(&config_path);
    let spec = UnitSpec { unit: &unit, ns, socket, log, kill_grace: args.kill_grace, exe: &exe };
    let mut cmd = Command::new(&run);
    cmd.args(build_systemd_run_args(&spec, std::env::vars_os(), std::env::args_os().skip(1), &file_env));
    // The user manager's bus, found from the uid as busctl's is (env.rs): a starter without
    // XDG_RUNTIME_DIR (env -i, cron) reaches it all the same.
    if let Some(dir) = g3d::paths::user_runtime_dir() {
        cmd.env("XDG_RUNTIME_DIR", dir).env_remove("DBUS_SESSION_BUS_ADDRESS");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| format!("{}: {e}", run.display()))?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_millis(args.service_start_timeout_ms)) {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!(
            "systemd-run {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim().replace('\n', "; ")
        )),
        Ok(Err(e)) => Err(format!("systemd-run: {e}")),
        Err(_) => {
            // SAFETY: the systemd-run this function started.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            Err(format!("the user manager didn't start {unit} within {} ms", args.service_start_timeout_ms))
        }
    }
}

/// `g3d-termd-<ns>-<pid>.service`, or for an explicit socket its path's hash: unique per start,
/// so a unit still being stopped after a holder's death never blocks the next one.
fn unit_name(ns: Option<&str>, socket: &Path) -> String {
    let id = match ns {
        Some(n) => n.to_owned(),
        None => {
            // FNV-1a: a short stable name for a path.
            let h = socket
                .as_os_str()
                .as_encoded_bytes()
                .iter()
                .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3));
            format!("sock-{:08x}", h as u32)
        }
    };
    format!("g3d-termd-{id}-{}.service", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{FileEnv, parse_config, read_config_best_effort};
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn service_env_forwards_session_and_daemon_runtime_vars() {
        let empty = FileEnv::default();
        for allowed in [
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "PATH",
            "LANG",
            "LANGUAGE",
            "LC_ALL",
            "LC_CTYPE",
            "TZ",
            "TMPDIR",
            "XDG_RUNTIME_DIR",
            "XDG_SESSION_TYPE",
            "XDG_SESSION_DESKTOP",
            "XDG_CURRENT_DESKTOP",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "DBUS_SESSION_BUS_ADDRESS",
            "SSH_AUTH_SOCK",
            "G3D_TERMD_DIR",
            "G3D_TERMD_ENV_SOURCE",
            "G3D_TERMD_CONFIG",
            "RUST_LOG",
            "RUST_BACKTRACE",
        ] {
            assert!(should_forward_env(allowed, &empty), "{allowed} should be forwarded");
        }
    }

    #[test]
    fn service_env_strips_harness_test_runner_and_secret_vars() {
        let empty = FileEnv::default();
        for blocked in [
            // AI / agent harnesses & tokens.
            "ANTIGRAVITY_CLI_ALIAS",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_SESSION_ID",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDE_PID",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "OPENAI_API_KEY",
            "GOOGLE_API_KEY",
            "AI_AGENT",
            "RMUXAI_BUS_DIR",
            "RMUXAI_TEST_TERMD_DIR",
            "AGENT_NAME",
            "AGENT_HOST",
            "G3D_RELAY_TOKEN",
            // Test / build runners & dynamic linker hooks.
            "NEXTEST_RUN_ID",
            "NEXTEST_EXECUTION_MODE",
            "CARGO_MANIFEST_DIR",
            "CARGO_TARGET_DIR",
            "RUSTC",
            "RUSTUP_HOME",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            // Non-daemon G3D_TERMD_* variables.
            "G3D_TERMD_BIN",
            "G3D_TERMD_SOCKET",
            "G3D_TERMD_ID",
            "G3D_TERMD_NS",
            // Scrubbed LC_*/XDG_* and generic credential names.
            "LC_TERMINAL",
            "LC_TERMINAL_VERSION",
            "XDG_ACTIVATION_TOKEN",
            "XDG_SESSION_TOKEN",
            "LC_CSRF_TOKEN",
            "FOO_CSRF_TOKEN",
            "APP_SECRET",
            "SERVICE_API_KEY",
            "DB_PASSWORD",
            "SESSION_COOKIE",
            // Invalid POSIX env names.
            "",
            "1BAD",
            "BASH_FUNC_f%%",
            "A=B",
        ] {
            assert!(!should_forward_env(blocked, &empty), "{blocked:?} must be scrubbed");
        }
    }

    #[test]
    fn service_env_test_hooks_are_only_forwarded_under_test_hooks_feature() {
        let empty = FileEnv::default();
        assert_eq!(should_forward_env("G3D_TERMD_TEST_HOOKS", &empty), cfg!(feature = "test-hooks"));
        assert_eq!(should_forward_env("G3D_TERMD_TEST_BRAIN_FAIL_FILE", &empty), cfg!(feature = "test-hooks"));
        assert!(!should_forward_env("G3D_TERMD_TEST_CSRF_TOKEN", &empty));
    }

    #[test]
    fn service_env_honours_termd_toml_pass_and_drop_while_keeping_scrub_and_secret_denylist() {
        let cfg = parse_config(
            r#"
            [env]
            pass = ["EDITOR", "KEEP_*", "CUSTOM_TOKEN", "CLAUDE_CODE_*", "G3D_TERMD_*"]
            drop = ["DISPLAY", "KEEP_DROPPED"]
            "#,
        )
        .unwrap();
        assert!(should_forward_env("EDITOR", &cfg));
        assert!(should_forward_env("KEEP_ME", &cfg));
        assert!(!should_forward_env("DISPLAY", &cfg), "drop removes from SESSION");
        assert!(!should_forward_env("KEEP_DROPPED", &cfg), "drop beats pass");
        assert!(!should_forward_env("CUSTOM_TOKEN", &cfg), "sensitive suffix blocked even when in pass");
        assert!(!should_forward_env("KEEP_SECRET", &cfg), "sensitive suffix blocked under pass prefix");
        assert!(!should_forward_env("CLAUDE_CODE_SESSION_ID", &cfg), "SCRUB blocked even when in pass");
        assert!(!should_forward_env("G3D_TERMD_BIN", &cfg), "G3D_TERMD_BIN blocked even when G3D_TERMD_* in pass");
    }

    #[test]
    fn filter_service_env_returns_sorted_allowed_names_and_skips_non_utf8() {
        let empty = FileEnv::default();
        let vars = vec![
            (OsString::from("WAYLAND_DISPLAY"), OsString::from("wayland-0")),
            (OsString::from("ANTIGRAVITY_CSRF_TOKEN"), OsString::from("secret")),
            (OsString::from("CLAUDE_CODE_MESSAGING_TOKEN"), OsString::from("secret")),
            (OsString::from("NEXTEST_RUN_ID"), OsString::from("abc")),
            (OsString::from("G3D_TERMD_BIN"), OsString::from("/var/tmp/termd")),
            (OsString::from("FOO_CSRF_TOKEN"), OsString::from("tok")),
            (OsString::from("HOME"), OsString::from("/home/user")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("XDG_RUNTIME_DIR"), OsString::from("/run/user/1000")),
            (OsString::from("LANG"), OsString::from("C.UTF-8")),
            (OsString::from("G3D_TERMD_DIR"), OsString::from("/tmp/g3d-test")),
            (OsString::from("HOME"), OsString::from("/home/user")),
            (OsString::from_vec(vec![0xff, b'X']), OsString::from("bad")),
        ];
        assert_eq!(
            filter_service_env(vars, &empty),
            vec!["G3D_TERMD_DIR", "HOME", "LANG", "PATH", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"]
        );
    }

    /// Counterfactual wiring test: exercises [`build_systemd_run_args`] directly (the sole builder
    /// [`start`] calls) to prove `--setenv=` is emitted for allowed daemon/session/`pass` names
    /// and NEVER emitted for caller harness, test-runner, or token names — even if accidentally
    /// listed in `termd.toml` `[env] pass`.
    #[test]
    fn build_systemd_run_args_wires_allowlist_and_blocks_harness_and_tokens() {
        let cfg = parse_config(
            r#"
            [env]
            pass = ["EDITOR", "TEAM_TOKEN", "CLAUDE_CODE_*", "G3D_TERMD_*"]
            drop = ["DISPLAY"]
            "#,
        )
        .unwrap();
        let caller_env = vec![
            ("HOME", "/srv/example"),
            ("PATH", "/usr/bin:/bin"),
            ("EDITOR", "nvim"),
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("ANTIGRAVITY_CLI_ALIAS", "agy"),
            ("ANTIGRAVITY_CSRF_TOKEN", "tok-agy"),
            ("CLAUDE_CODE_SESSION_ID", "sess-1"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "tok-cc"),
            ("NEXTEST_RUN_ID", "run-1"),
            ("G3D_TERMD_BIN", "/tmp/other/g3d-termd"),
            ("TEAM_TOKEN", "tok-team"),
            ("OTHER_TOKEN", "tok-other"),
        ];
        let caller_args: Vec<OsString> =
            ["--ns", "demo", "--daemon", "--config", "/etc/g3d/termd.toml"].into_iter().map(OsString::from).collect();
        let spec = UnitSpec {
            unit: "g3d-termd-demo-42.service",
            ns: Some("demo"),
            socket: Path::new("/run/user/1000/g3d/termd-demo.sock"),
            log: Path::new("/tmp/termd-demo.log"),
            kill_grace: 2,
            exe: Path::new("/usr/bin/g3d-termd"),
        };

        let args = build_systemd_run_args(&spec, caller_env, caller_args, &cfg);
        let setenv_args: Vec<String> =
            args.iter().filter_map(|a| a.to_str()).filter(|a| a.starts_with("--setenv=")).map(str::to_owned).collect();

        assert_eq!(setenv_args, vec!["--setenv=EDITOR", "--setenv=HOME", "--setenv=PATH", "--setenv=WAYLAND_DISPLAY"]);
        for forbidden in [
            "DISPLAY",
            "ANTIGRAVITY_CLI_ALIAS",
            "ANTIGRAVITY_CSRF_TOKEN",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "NEXTEST_RUN_ID",
            "G3D_TERMD_BIN",
            "TEAM_TOKEN",
            "OTHER_TOKEN",
        ] {
            assert!(
                !setenv_args.iter().any(|s| s == &format!("--setenv={forbidden}")),
                "forbidden --setenv={forbidden} leaked into systemd-run args: {setenv_args:?}"
            );
        }

        // Verify `--` separator, `--daemon` stripped, and `--systemd-unit` appended.
        let sep = args.iter().position(|a| a == "--").expect("missing -- separator");
        let after: Vec<&str> = args[sep + 1..].iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            after,
            vec![
                "/usr/bin/g3d-termd",
                "--ns",
                "demo",
                "--config",
                "/etc/g3d/termd.toml",
                "--systemd-unit",
                "g3d-termd-demo-42.service",
            ]
        );
    }

    #[test]
    fn read_config_best_effort_loads_valid_and_falls_back_on_missing_or_invalid() {
        struct RemoveDir(std::path::PathBuf);
        impl Drop for RemoveDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("g3d-service-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = RemoveDir(dir.clone());

        let path = dir.join("termd.toml");
        assert_eq!(read_config_best_effort(&path), FileEnv::default());

        std::fs::write(&path, "[env]\npass = [\"EDITOR\"]\ndrop = [\"TMPDIR\"]\n").unwrap();
        let loaded = read_config_best_effort(&path);
        assert_eq!(loaded.pass, vec!["EDITOR"]);
        assert_eq!(loaded.drop, vec!["TMPDIR"]);

        std::fs::write(&path, "not valid toml = = =\n").unwrap();
        assert_eq!(read_config_best_effort(&path), FileEnv::default());
    }
}
