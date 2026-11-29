//! Placing a process outside the gateway's own service cgroup.
//!
//! The installed user unit is `KillMode=mixed`: after the gateway's own
//! shutdown, a restart, a stop or a crash ends every process left in its
//! cgroup. That is what cleans up ACP adapters, MCP stdio servers and probes. A few processes must outlive
//! the gateway instead -- the detached `restart`/`update` child that is busy
//! restarting it, and the shared agent servers the next gateway adopts (DeepSeek
//! Harness, the OpenCode service, the Codex shared daemon). [`detached_unit`]
//! gives each of those its own transient unit.
//!
//! The unit is a *scope* (`systemd-run --user --scope`), not a service:
//! `systemd-run` moves itself into the new scope and then execs the command, so
//! the pid the caller waits on is the command itself, with its exit status,
//! environment (including per-spawn MCP credentials, which therefore never
//! appear on a command line), working directory and file descriptors exactly as
//! the caller set them. A transient *service* would start from the user
//! manager's environment, report success as soon as it was queued, and write to
//! the journal instead of the caller's log.
//!
//! Outside a systemd service (`INVOCATION_ID` absent: a foreground `run`, the
//! pid-file `start`, macOS, non-systemd Linux) or without `systemd-run`, the
//! command runs directly in a new session (`setsid`), which is all those cases
//! ever needed. Both paths start a new session, so neither depends on which
//! one was taken.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest as _, Sha256};

/// Where [`detached_unit`] puts a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// A transient scope under the user manager, started by this `systemd-run`.
    Scope(PathBuf),
    /// Directly, in a new session.
    Direct,
}

impl Placement {
    /// Scope when this process is a systemd service and `systemd-run` is on
    /// `PATH`; direct everywhere else. systemd sets `INVOCATION_ID` for every
    /// unit it starts and nothing else does.
    ///
    /// Unit tests always get [`Placement::Direct`]: `cargo test` run from a
    /// shell inside a service inherits its `INVOCATION_ID`, and a test must not
    /// create units under the real user manager unless it asks for one.
    pub(crate) fn detect() -> Self {
        if cfg!(test) || !cfg!(target_os = "linux") || std::env::var_os("INVOCATION_ID").is_none() {
            return Self::Direct;
        }
        match crate::agents::tasks::find_on_path("systemd-run") {
            Some(program) => Self::Scope(program),
            None => Self::Direct,
        }
    }

    pub(crate) fn is_scope(&self) -> bool {
        matches!(self, Self::Scope(_))
    }
}

/// `command`, rewritten to run in the transient scope `<unit>.scope` for
/// [`Placement::Scope`] (callers pass [`Placement::detect`]), or directly in a
/// new session for [`Placement::Direct`]. See the module documentation.
///
/// Program, arguments, environment changes and working directory are carried
/// over; standard streams are left for the caller to set on the result.
pub(crate) fn detached_unit(command: &Command, unit: &str, placement: &Placement) -> Command {
    let mut wrapped = match placement {
        Placement::Direct => Command::new(command.get_program()),
        Placement::Scope(systemd_run) => {
            let mut wrapped = Command::new(systemd_run);
            wrapped
                .args(["--user", "--scope", "--collect", "--quiet"])
                .arg(format!("--unit={unit}"))
                .arg("--")
                .arg(command.get_program());
            wrapped
        }
    };
    wrapped.args(command.get_args());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => wrapped.env(name, value),
            None => wrapped.env_remove(name),
        };
    }
    if let Some(dir) = command.get_current_dir() {
        wrapped.current_dir(dir);
    }
    new_session(&mut wrapped);
    wrapped
}

#[cfg(unix)]
fn new_session(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: `setsid` is async-signal-safe and runs only in the forked child,
    // before exec. The closure touches no memory shared with the parent.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(not(unix))]
fn new_session(_command: &mut Command) {}

/// A stable unit name for one long-lived process of this installation:
/// `muqun-<kind>-<8 hex>`, the hex derived from `key` (the state directory), so
/// two installations under one user manager never share a name. Always a valid
/// systemd unit name, at most 70 bytes.
pub(crate) fn unit_name(kind: &str, key: &OsStr) -> String {
    let digest = Sha256::digest(key.as_encoded_bytes());
    format!("muqun-{}-{}", sanitized(kind), hex::encode(&digest[..4]))
}

/// The stable scope name for agent server `name` of this installation:
/// `muqun-agent-<name>-<hash of the state directory>`.
pub(crate) fn agent_unit(name: &str) -> String {
    let state = crate::state_dir()
        .map(PathBuf::into_os_string)
        .unwrap_or_default();
    unit_name(&format!("agent-{name}"), &state)
}

/// A unit name no other call in any process has used: `<base>-<pid>-<ms>-<n>`.
/// For one-shot children, and for a launcher whose stable name is still held
/// by an earlier scope.
pub(crate) fn unique_unit_name(base: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!(
        "{}-{}-{millis}-{}",
        sanitized(base),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// ASCII letters, digits and `-`, at most 64 bytes, never empty.
fn sanitized(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() {
        String::from("process")
    } else {
        clean
    }
}

/// Whether the scope `<unit>.scope` exists and is not yet inactive. A scope
/// with `--collect` disappears once its last process exits, so an active one
/// means the earlier process (or something it forked) is still running.
pub(crate) async fn scope_active(unit: &str) -> bool {
    tokio::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet"])
        .arg(format!("{unit}.scope"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// The scope name a launcher should use: `stable` unless an earlier scope of
/// that name is still active (an `opencode service start` whose server is
/// still shutting down, say), then a fresh suffixed name. A launcher exits once
/// its server is up, and the server itself refuses a duplicate, so starting
/// it under a second name is safe; failing on the name collision would not be.
pub(crate) async fn launcher_unit(stable: &str, placement: &Placement) -> String {
    if placement.is_scope() && scope_active(stable).await {
        let fresh = unique_unit_name(stable);
        tracing::info!("{stable}.scope is still active; starting this launcher as {fresh}.scope");
        fresh
    } else {
        stable.to_owned()
    }
}

/// Log a warning when `pid` (named `what`) shares this gateway's own service
/// cgroup. Such a process would be killed with the gateway under
/// `KillMode=mixed`; herdr-core is expected to place itself in its own
/// `hc-serve-*` unit.
pub(crate) fn warn_if_in_own_cgroup(pid: u32, what: &str) {
    #[cfg(target_os = "linux")]
    {
        let read = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok();
        let (Some(own), Some(other)) = (read("self"), read(&pid.to_string())) else {
            return;
        };
        if own.trim().ends_with(".service") && own == other {
            tracing::warn!(
                "{what} (pid {pid}) runs in the gateway's own service cgroup ({}); \
                 it will be stopped whenever the gateway restarts",
                own.trim()
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, what);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn without_systemd_the_direct_command_runs_unchanged_in_a_new_session() {
        let mut direct = Command::new("/bin/sh");
        direct
            .args([
                "-c",
                r#"printf '%s %s' "$PROBE" "$(pwd)"; sleep 0.5; exit 3"#,
            ])
            .env("PROBE", "carried")
            .current_dir("/");
        let mut command = detached_unit(&direct, "muqun-test", &Placement::Direct);
        assert_eq!(command.get_program(), "/bin/sh");
        let child = command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        // SAFETY: getsid only reads the session of a live child.
        let (sid, own) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
        assert_eq!(sid, pid, "the child leads its own session");
        assert_ne!(sid, own);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "carried /");
    }

    #[test]
    fn unit_names_are_valid_bounded_and_distinct_per_installation() {
        let a = unit_name(
            "agent-deepseek",
            OsStr::new("/home/a/.local/share/muqun-gateway"),
        );
        let b = unit_name("agent-deepseek", OsStr::new("/tmp/other-state"));
        assert_ne!(a, b);
        assert_eq!(
            a,
            unit_name(
                "agent-deepseek",
                OsStr::new("/home/a/.local/share/muqun-gateway")
            )
        );
        let hostile = unit_name(&"x/../é\n".repeat(40), OsStr::new(""));
        let unique = unique_unit_name(&hostile);
        assert_ne!(unique, unique_unit_name(&hostile));
        for name in [a, hostile, unique] {
            assert!(name.len() + ".scope".len() <= 255, "{name}");
            assert!(name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        }
    }

    /// Needs a real user systemd manager. Run with
    /// `cargo test -- --ignored scope_ --test-threads=1` from a shell that can
    /// reach `systemctl --user`.
    #[test]
    #[ignore = "starts a transient scope under the real user systemd manager"]
    fn scope_placement_runs_the_same_pid_outside_the_callers_cgroup() {
        let Some(systemd_run) = crate::agents::tasks::find_on_path("systemd-run") else {
            panic!("systemd-run is not on PATH");
        };
        let unit = unique_unit_name("muqun-scope-test");
        let mut direct = Command::new("/bin/sh");
        direct
            .args([
                "-c",
                r#"read pid _ < /proc/self/stat; printf '%s|%s|%s' "$pid" "$PROBE" "$(cat /proc/self/cgroup)"; exit 4"#,
            ])
            .env("PROBE", "carried");
        let mut command = detached_unit(&direct, &unit, &Placement::Scope(systemd_run));
        let child = command
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let spawned = child.id();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(4));
        let text = String::from_utf8(output.stdout).unwrap();
        let fields: Vec<&str> = text.split('|').collect();
        assert_eq!(fields[0], spawned.to_string(), "systemd-run execs in place");
        assert_eq!(fields[1], "carried");
        assert!(
            fields[2].trim().ends_with(&format!("/{unit}.scope")),
            "{}",
            fields[2]
        );
    }
}
