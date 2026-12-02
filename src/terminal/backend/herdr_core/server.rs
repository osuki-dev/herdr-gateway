//! The herdr-core server the gateway owns: the embedded executable, its
//! private socket directory, startup, the protocol-generation check and the
//! upgrade of an older running server.
//!
//! Nothing here looks on `PATH`, downloads anything or reads `latest.json`:
//! the only executable ever started is the one compiled into this binary
//! (`build.rs`, `herdr-core.pin`), written out under the gateway's state
//! directory in a directory named for its version.
//!
//! Everything is blocking and takes explicit paths, so tests can point it at a
//! scratch directory; [`ensure`] is the async entry point.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::PROTOCOL_GENERATION;

/// The herdr-core release compiled into this build (`herdr-core.pin`).
pub const VERSION: &str = env!("MUQUN_HERDR_CORE_VERSION");
/// Whether this build carries herdr-core at all. False on targets without an
/// upstream build and on every non-Unix target.
pub const EMBEDDED: bool = cfg!(herdr_core_embedded);
/// `HC_SESSION` of the gateway's server: its state lives in herdr-core's own
/// `$XDG_STATE_HOME/herdr-core/muqun`, apart from any `hc` the user runs.
pub const SESSION: &str = "muqun";

#[cfg(herdr_core_embedded)]
static BINARY: &[u8] = include_bytes!(env!("MUQUN_HERDR_CORE_PATH"));
#[cfg(herdr_core_embedded)]
const BINARY_SHA256: &str = env!("MUQUN_HERDR_CORE_SHA256");

const SOCKET_NAME: &str = "hc.sock";
/// macOS `sun_path` holds 103 bytes; herdr-core puts `hc.holder.<8hex>.sock`
/// beside the socket, 16 bytes longer than `hc.sock`.
const MAX_SOCKET_PATH: usize = 86;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const START_TIMEOUT: Duration = Duration::from_secs(20);
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// herdr-core waits for ~3 s of keyboard quiet before `terminal.keys`, which
/// made a key-bar press right after typing take 3 s (review B2). The gateway
/// does not use herdr-core's agent delivery the pause protects. This is an
/// undocumented knob of the pinned release (`HC_QUIET_MS`); a server started
/// by something else keeps its own value.
const QUIET_MS: &str = "50";

/// What a running server said in `hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub version: String,
    pub generation: u32,
}

/// `<state>/herdr-core`: where the embedded executable is written.
pub fn binary_root() -> anyhow::Result<PathBuf> {
    Ok(crate::platform::store::state_dir()?.join("herdr-core"))
}

/// The file name of the written executable. macOS shows it to the user: as
/// the program asking in privacy prompts (Documents, Desktop, external
/// disks) and in Activity Monitor, so there it is a Muqun name. Renaming
/// keeps the executable's code signature and so the user's grants.
pub(crate) const EXECUTABLE: &str = if cfg!(target_os = "macos") {
    "Muqun Terminal"
} else {
    "herdr-core"
};

/// Write the embedded executable to `<root>/<version>/<EXECUTABLE>` unless an
/// identical copy is already there, and return its path. The directories are
/// `0700`, the file `0755`, the write atomic.
pub fn materialise(root: &Path) -> anyhow::Result<PathBuf> {
    #[cfg(herdr_core_embedded)]
    {
        materialise_bytes(root, VERSION, BINARY, BINARY_SHA256)
    }
    #[cfg(not(herdr_core_embedded))]
    {
        let _ = root;
        anyhow::bail!("this build of muqun-gateway does not include the terminal service")
    }
}

pub(crate) fn materialise_bytes(
    root: &Path,
    version: &str,
    bytes: &[u8],
    sha256: &str,
) -> anyhow::Result<PathBuf> {
    private_dir(root)?;
    let dir = root.join(version);
    private_dir(&dir)?;
    let path = dir.join(EXECUTABLE);
    if file_sha256(&path).as_deref() == Some(sha256) {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        return Ok(path);
    }
    let staging = dir.join(format!(
        ".herdr-core.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&staging)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))?;
        fs::rename(&staging, &path)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&staging);
        return Err(error).with_context(|| format!("could not write {}", path.display()));
    }
    Ok(path)
}

fn file_sha256(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(crate::hex(Sha256::digest(&bytes).as_slice()))
}

/// Create `dir` (`0700`) if it is missing, then insist it is a real directory
/// (not a symlink), owned by this user, and closed to everyone else. Fails
/// closed rather than trusting a directory someone else could have prepared.
pub(crate) fn private_dir(dir: &Path) -> anyhow::Result<()> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("could not create {}", dir.display()))?;
            fs::symlink_metadata(dir)?
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", dir.display()))
        }
    };
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        meta.file_type().is_dir() && !meta.file_type().is_symlink(),
        "{} is not a directory; refusing to use it for herdr-core",
        dir.display()
    );
    anyhow::ensure!(
        meta.uid() == euid,
        "{} belongs to uid {}, not this user; refusing to use it for herdr-core",
        dir.display(),
        meta.uid()
    );
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not restrict {}", dir.display()))?;
    }
    Ok(())
}

/// A debug build's override of the terminal socket, for tests that run the
/// gateway binary on scratch state. Release builds never read it.
#[cfg(debug_assertions)]
pub const DEBUG_SOCKET_ENV: &str = "MUQUN_GATEWAY_DEBUG_TERMINAL_SOCKET";

/// The socket the built-in terminal uses: always the gateway's own private
/// one ([`default_socket`]). A `socket_path` an older config still carries
/// is no longer a choice; it is followed only while a server of this
/// gateway's own copy still holds live terminals there
/// ([`retired_socket_choice`]), so moving to the default socket never
/// orphans them. Unit tests point a session at a scratch server through it.
pub fn session_socket(configured: &str) -> anyhow::Result<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(debug) = std::env::var_os(DEBUG_SOCKET_ENV).filter(|v| !v.is_empty()) {
        return checked_socket(&debug.to_string_lossy());
    }
    #[cfg(test)]
    if !configured.trim().is_empty() {
        return checked_socket(configured);
    }
    let default = default_socket()?;
    let note = retired_note();
    // The remembered path first: the one a start was last told the core
    // listens at, or the one a config written since no longer carries.
    let legacy = note
        .as_ref()
        .and_then(|note| fs::read_to_string(note).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| configured.trim().to_owned());
    if legacy.is_empty() || Path::new(&legacy) == default {
        return Ok(default);
    }
    static CHECKED: Mutex<Option<(PathBuf, Instant, Retired)>> = Mutex::new(None);
    let chosen = retired_socket_choice(Path::new(&legacy), default, &MOVED, |socket| {
        let mut checked = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((path, at, found)) = checked.as_ref() {
            if path == socket && at.elapsed() < Duration::from_secs(15) {
                return *found;
            }
        }
        let found = match binary_root() {
            Ok(root) => retired_state(socket, &root),
            Err(_) => Retired::Unknown,
        };
        *checked = Some((socket.to_path_buf(), Instant::now(), found));
        found
    });
    // Kept until the move is final, so a config written meanwhile (which
    // drops `socket_path`) does not lose a socket still to be followed.
    if let Some(note) = note {
        if MOVED.load(std::sync::atomic::Ordering::Acquire) {
            let _ = fs::remove_file(&note);
        } else if fs::read_to_string(&note).ok().as_deref().map(str::trim) != Some(legacy.as_str())
        {
            let _ = fs::write(&note, &legacy);
        }
    }
    Ok(chosen)
}

/// Whether the terminal has moved off a retired socket for good.
static MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `<state>/herdr-core/retired-socket`: the retired socket still followed,
/// kept across config writes.
fn retired_note() -> Option<PathBuf> {
    crate::platform::store::state_dir()
        .ok()
        .map(|dir| dir.join("herdr-core").join("retired-socket"))
}

/// Follow `socket` again (a start found the core listening there with live
/// terminals): remembered, and the move undone until it empties.
pub(crate) fn remember_retired(socket: &Path) {
    if let Some(note) = retired_note() {
        if let Some(dir) = note.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(&note, socket.to_string_lossy().as_bytes());
    }
    MOVED.store(false, std::sync::atomic::Ordering::Release);
}

/// What a retired `socket_path` holds, as far as can be told now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retired {
    /// A server of this gateway's own copy, reached through a private
    /// directory, reported live terminals there.
    Held,
    /// This gateway's own server, positively identified, listing no live
    /// terminal: nothing a user runs is there, so it is stopped on the move.
    Empty,
    /// Certainly nothing to stay for: an unusable or non-private path,
    /// nothing listening, another user's or another copy's server.
    Gone,
    /// Could not be told right now (a failed or garbled answer).
    Unknown,
}

/// Where the terminals are while a retired `socket_path` is still in a
/// config: `legacy` only while `state` says [`Retired::Held`]. Anything
/// certainly not held moves to `default` for good (`moved`); an
/// [`Retired::Empty`] server of this gateway's own is stopped first, since
/// herdr-core runs one core per session and a second one could not start at
/// `default` while it listens (a stop that fails is retried on the next
/// call). [`Retired::Unknown`] uses `default` for now and asks again later,
/// so a passing failure never strands live terminals and never keeps an
/// unidentified socket. Logged once each way.
pub(crate) fn retired_socket_choice(
    legacy: &Path,
    default: PathBuf,
    moved: &std::sync::atomic::AtomicBool,
    state: impl Fn(&Path) -> Retired,
) -> PathBuf {
    use std::sync::atomic::{AtomicBool, Ordering};
    static KEPT_LOGGED: AtomicBool = AtomicBool::new(false);
    static UNKNOWN_LOGGED: AtomicBool = AtomicBool::new(false);
    if moved.load(Ordering::Acquire) {
        return default;
    }
    match state(legacy) {
        Retired::Held => {
            if !KEPT_LOGGED.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    "the built-in terminal stays on {} while its terminals there are open; it \
                     moves to {} once they are closed (socket_path is no longer a setting)",
                    legacy.display(),
                    default.display()
                );
            }
            legacy.to_path_buf()
        }
        Retired::Unknown => {
            if !UNKNOWN_LOGGED.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    "could not tell whether this gateway's terminal server on {} still holds \
                     terminals; using {} meanwhile and asking again",
                    legacy.display(),
                    default.display()
                );
            }
            default
        }
        found @ (Retired::Gone | Retired::Empty) => {
            if found == Retired::Empty {
                if let Err(error) = stop_own_server(legacy) {
                    tracing::warn!("{error:#}");
                    return default;
                }
            }
            if !moved.swap(true, Ordering::AcqRel) {
                tracing::info!(
                    "the built-in terminal uses {}{}; the socket_path {} in the config is \
                     ignored and dropped when the config is next written",
                    default.display(),
                    if found == Retired::Empty {
                        " (this gateway's empty server on the old socket was stopped)"
                    } else {
                        ""
                    },
                    legacy.display()
                );
            }
            default
        }
    }
}

/// Stop this gateway's own server on `socket` and wait for it to go. Only
/// called for one [`retired_state`] found empty: herdr-core's `server.stop`
/// ends the programs in its terminals, and it has none live -- only finished
/// terminals' records and idle holders go with it.
pub(crate) fn stop_own_server(socket: &Path) -> anyhow::Result<()> {
    let _ = request(socket, "server.stop", json!({}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if matches!(probe(socket), Ok(None)) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!(
        "could not stop this gateway's own (empty) terminal server on {socket}, which keeps \
         the built-in terminal from starting on its own socket; it is retried on the next \
         pass. To stop it by hand: HC_SESSION={SESSION} HC_SOCKET={socket} \
         <state>/herdr-core/<version>/herdr-core server stop",
        socket = socket.display()
    )
}

/// What the retired socket `socket` holds: [`Retired::Held`] only when its
/// directory passes the private-directory checks, the kernel says the
/// listening process is this user's and runs from this gateway's own copy
/// under `root`, and that server lists a live terminal; [`Retired::Empty`]
/// when all that holds but it lists none.
pub(crate) fn retired_state(socket: &Path, root: &Path) -> Retired {
    if checked_socket(&socket.to_string_lossy()).is_err() {
        return Retired::Gone;
    }
    match listener_ownership(socket, root) {
        Ok(Some(true)) => {}
        Ok(Some(false)) | Ok(None) => return Retired::Gone,
        Err(_) => return Retired::Unknown,
    }
    match probe(socket) {
        Ok(Some(_)) => {}
        _ => return Retired::Unknown,
    }
    match request(socket, "terminal.list", json!({ "all": false })) {
        Ok(Some(reply)) => match reply["result"]["terminals"].as_array() {
            Some(terminals) if terminals.iter().any(|t| t["state"] == "live") => Retired::Held,
            Some(_) => Retired::Empty,
            None => Retired::Unknown,
        },
        _ => Retired::Unknown,
    }
}

/// The socket a refused `server start` says the session's core already
/// listens at: herdr-core runs one core per session and state.
fn listening_elsewhere(detail: &str) -> Option<PathBuf> {
    let rest = detail.split("the core listens at ").nth(1)?;
    let end = rest.find(", but").unwrap_or(rest.len());
    let path = rest[..end].trim().trim_matches('"');
    Path::new(path).is_absolute().then(|| PathBuf::from(path))
}

/// Whether the process listening on `socket` is this gateway's own copy:
/// `None` when nothing listens, `Some(false)` for another user's process or
/// another executable. Taken from the kernel's peer credentials, never from
/// anything the server says about itself.
fn listener_ownership(socket: &Path, root: &Path) -> anyhow::Result<Option<bool>> {
    let Ok(stream) = UnixStream::connect(socket) else {
        return Ok(None);
    };
    let (pid, uid) = peer_credentials(&stream)?;
    // SAFETY: geteuid has no preconditions.
    if uid != unsafe { libc::geteuid() } {
        return Ok(Some(false));
    }
    #[cfg(test)]
    if pid == std::process::id() {
        // A test's in-process stand-in for herdr-core.
        return Ok(Some(true));
    }
    let exe = process_executable(pid)
        .with_context(|| format!("cannot tell which executable runs pid {pid}"))?;
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Ok(Some(exe.starts_with(&root)))
}

/// The pid and uid of the process at the other end of `stream`, from the
/// kernel: `SO_PEERCRED` on Linux, `LOCAL_PEERPID` and `getpeereid` on macOS.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_credentials(stream: &UnixStream) -> anyhow::Result<(u32, u32)> {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid socket and an out-buffer of the advertised size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    anyhow::ensure!(rc == 0 && cred.pid > 0, "no peer credentials");
    Ok((cred.pid as u32, cred.uid))
}

#[cfg(target_os = "macos")]
fn peer_credentials(stream: &UnixStream) -> anyhow::Result<(u32, u32)> {
    use std::os::fd::AsRawFd as _;
    let fd = stream.as_raw_fd();
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: a valid socket and an out-buffer of the advertised size.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    anyhow::ensure!(rc == 0 && pid > 0, "no peer pid");
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: a valid socket and two out-parameters.
    let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
    anyhow::ensure!(rc == 0, "no peer uid");
    Ok((pid as u32, uid))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn peer_credentials(_stream: &UnixStream) -> anyhow::Result<(u32, u32)> {
    anyhow::bail!("peer credentials are not available on this platform")
}

/// `configured` as a socket whose directory is private.
fn checked_socket(configured: &str) -> anyhow::Result<PathBuf> {
    let socket = PathBuf::from(configured);
    let parent = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .with_context(|| format!("herdr-core socket {configured} has no directory"))?;
    private_dir(parent)?;
    check_length(&socket)?;
    Ok(socket)
}

/// `$XDG_RUNTIME_DIR/muqun-gateway/hc.sock`, else
/// `<state>/herdr-core/run/hc.sock`; never a shared directory such as `/tmp`.
pub fn default_socket() -> anyhow::Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    // A test never resolves the user's own runtime socket, where the
    // installed gateway's herdr-core listens: only the test state directory.
    #[cfg(test)]
    let runtime: Option<PathBuf> = runtime.and(None);
    let state = crate::platform::store::state_dir().ok();
    default_socket_in(runtime.as_deref(), state.as_deref())
}

pub(crate) fn default_socket_in(
    runtime: Option<&Path>,
    state: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let candidates = [
        runtime.map(|dir| dir.join("muqun-gateway")),
        state.map(|dir| dir.join("herdr-core").join("run")),
    ];
    let mut too_long = Vec::new();
    for dir in candidates.into_iter().flatten() {
        let socket = dir.join(SOCKET_NAME);
        if check_length(&socket).is_err() {
            too_long.push(socket.display().to_string());
            continue;
        }
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        private_dir(&dir)?;
        return Ok(socket);
    }
    anyhow::bail!(
        "no usable herdr-core socket directory (too long for a Unix socket: {}); set \
         XDG_RUNTIME_DIR to a short private directory",
        if too_long.is_empty() {
            "none found".to_owned()
        } else {
            too_long.join(", ")
        }
    )
}

fn check_length(socket: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        socket.as_os_str().len() <= MAX_SOCKET_PATH,
        "herdr-core socket path {} is longer than {MAX_SOCKET_PATH} bytes",
        socket.display()
    );
    Ok(())
}

/// One JSON-RPC request on a connection of its own. `Ok(None)`: nothing is
/// listening on `socket`.
fn request(socket: &Path, method: &str, params: Value) -> anyhow::Result<Option<Value>> {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return Ok(None);
    };
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut line = serde_json::to_vec(&request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .with_context(|| format!("herdr-core on {} did not answer {method}", socket.display()))?;
    let reply = serde_json::from_str(reply.trim()).with_context(|| {
        format!(
            "herdr-core on {} answered {method} with garbage",
            socket.display()
        )
    })?;
    Ok(Some(reply))
}

/// Ask the server on `socket` who it is. `Ok(None)`: nothing is listening.
pub fn probe(socket: &Path) -> anyhow::Result<Option<Running>> {
    let Some(reply) = request(
        socket,
        "hello",
        json!({ "generation": PROTOCOL_GENERATION, "framed": false }),
    )?
    else {
        return Ok(None);
    };
    if let Some(error) = reply.get("error") {
        let kind = error["data"]["kind"].as_str().unwrap_or_default();
        let message = error["message"].as_str().unwrap_or("hello refused");
        anyhow::ensure!(
            kind != "unsupported_generation",
            "{}",
            generation_mismatch(socket, message)
        );
        anyhow::bail!(
            "herdr-core on {} refused hello: {message}",
            socket.display()
        );
    }
    let result = &reply["result"];
    Ok(Some(Running {
        version: result["version"].as_str().unwrap_or_default().to_owned(),
        generation: result["generation"]
            .as_u64()
            .and_then(|g| u32::try_from(g).ok())
            .unwrap_or(0),
    }))
}

fn generation_mismatch(socket: &Path, detail: &str) -> String {
    format!(
        "the herdr-core server on {} does not speak protocol generation {PROTOCOL_GENERATION} \
         ({detail}); its terminals are left running. Stop it with `HC_SESSION={SESSION} \
         HC_SOCKET={} herdr-core server stop` to let this gateway start herdr-core {VERSION}",
        socket.display(),
        socket.display()
    )
}

/// Serialises start and upgrade attempts within this process.
static ENSURE: Mutex<()> = Mutex::new(());

/// Make sure a usable server answers on `socket`, starting the embedded
/// herdr-core when nothing does and upgrading one older than it in place.
///
/// An older server is replaced with `herdr-core update --from <embedded>`:
/// herdr-core's own planned restart, which keeps every terminal's program
/// running in the holder that owns it. A newer one (the gateway was rolled
/// back) is kept as it is: herdr-core state only moves forward. A server of
/// another protocol generation is an error and is left alone.
pub fn ensure_blocking(socket: &Path, root: &Path) -> anyhow::Result<Running> {
    ensure_with(socket, root, &[])
}

/// [`ensure_blocking`], with extra environment for a server it starts (tests
/// give theirs a scratch `XDG_STATE_HOME`).
pub(crate) fn ensure_with(
    socket: &Path,
    root: &Path,
    env: &[(&str, &Path)],
) -> anyhow::Result<Running> {
    let _guard = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
    let running = match probe(socket)? {
        Some(running) => running,
        None => {
            let binary = materialise(root)?;
            let start = || {
                run(
                    server_command(&binary, socket, env).args(["--json", "server", "start"]),
                    START_TIMEOUT,
                )
            };
            if let Err(error) = start() {
                let detail = format!("{error:#}");
                let Some(elsewhere) = listening_elsewhere(&detail).filter(|x| x != socket) else {
                    return Err(error.context("could not start herdr-core"));
                };
                match retired_state(&elsewhere, root) {
                    Retired::Empty => {
                        stop_own_server(&elsewhere)?;
                        tracing::info!(
                            "stopped this gateway's empty terminal server on {}, which kept it \
                             from starting on {}",
                            elsewhere.display(),
                            socket.display()
                        );
                        start().context("could not start herdr-core")?;
                    }
                    Retired::Held => {
                        remember_retired(&elsewhere);
                        anyhow::bail!(
                            "this gateway's terminal server still runs on {} with open \
                             terminals; the built-in terminal uses it until they are closed",
                            elsewhere.display()
                        );
                    }
                    _ => return Err(error.context("could not start herdr-core")),
                }
            }
            wait_ready(socket)?
        }
    };
    anyhow::ensure!(
        running.generation == PROTOCOL_GENERATION,
        "{}",
        generation_mismatch(socket, &format!("it speaks {}", running.generation))
    );
    ensure_own(socket, root)?;
    match compare_versions(&running.version, VERSION) {
        std::cmp::Ordering::Less => {
            let binary = materialise(root)?;
            tracing::info!(
                "upgrading herdr-core {} on {} to {VERSION}; terminals keep running",
                running.version,
                socket.display()
            );
            run(
                server_command(&binary, socket, env)
                    .args(["--json", "update", "--from"])
                    .arg(&binary),
                UPGRADE_TIMEOUT,
            )
            .context("could not upgrade herdr-core")?;
            let upgraded = wait_ready(socket)?;
            anyhow::ensure!(
                compare_versions(&upgraded.version, VERSION).is_ge(),
                "herdr-core on {} is still {} after the upgrade to {VERSION}",
                socket.display(),
                upgraded.version
            );
            Ok(upgraded)
        }
        _ => Ok(running),
    }
}

/// Async [`ensure_blocking`].
pub async fn ensure(socket: PathBuf, root: PathBuf) -> anyhow::Result<Running> {
    tokio::task::spawn_blocking(move || ensure_blocking(&socket, &root))
        .await
        .context("herdr-core startup worker failed")?
}

fn wait_ready(socket: &Path) -> anyhow::Result<Running> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Some(running) = probe(socket)? {
            return Ok(running);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "herdr-core did not answer on {} within {}s",
            socket.display(),
            READY_TIMEOUT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// [`ensure_own`]'s refusal, as a type so a status can tell it from an outage
/// without reading the message.
#[derive(Debug)]
pub(crate) struct ForeignServer(pub String);

impl std::fmt::Display for ForeignServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForeignServer {}

/// Refuse a server that does not run from this gateway's own copy (any version
/// under `root`): one started from another `herdr-core` keeps that launcher's
/// environment and state location across every restart and upgrade, so the
/// gateway leaves it, and its terminals, alone.
fn ensure_own(socket: &Path, root: &Path) -> anyhow::Result<()> {
    // Who listens, from the kernel: not a pid the server reports itself.
    let stream = UnixStream::connect(socket)
        .with_context(|| format!("herdr-core on {} went away", socket.display()))?;
    let (pid, uid) = peer_credentials(&stream)
        .with_context(|| format!("cannot tell who runs herdr-core on {}", socket.display()))?;
    drop(stream);
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if uid != euid {
        return Err(ForeignServer(format!(
            "the herdr-core server on {} runs as uid {uid}, not this user; it and its \
             terminals are left running",
            socket.display()
        ))
        .into());
    }
    #[cfg(test)]
    if pid == std::process::id() {
        // A test's in-process stand-in for herdr-core.
        return Ok(());
    }
    crate::platform::scope::warn_if_in_own_cgroup(pid, "the herdr-core server");
    let exe = process_executable(pid).with_context(|| {
        format!(
            "cannot tell which executable runs herdr-core pid {pid} on {}",
            socket.display()
        )
    })?;
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if !exe.starts_with(&root) {
        return Err(ForeignServer(format!(
            "the herdr-core server on {socket} runs {exe}, not this gateway's own copy under \
             {root}; it and its terminals are left running. Stop it once the way it was started \
             (same HC_SESSION, HC_SOCKET={socket} and XDG_STATE_HOME: `herdr-core server stop`, \
             which ends the programs in its terminals) and the gateway starts its own",
            socket = socket.display(),
            exe = exe.display(),
            root = root.display(),
        ))
        .into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // A copy replaced on disk while it runs reads as "<path> (deleted)".
    let text = exe.to_string_lossy();
    Some(PathBuf::from(
        text.strip_suffix(" (deleted)").unwrap_or(&text),
    ))
}

#[cfg(target_os = "macos")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let mut buffer = [0_u8; 4096];
    // SAFETY: a writable buffer of the advertised capacity.
    let size =
        unsafe { libc::proc_pidpath(pid as i32, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let size = usize::try_from(size).ok().filter(|size| *size > 0)?;
    let path = PathBuf::from(std::str::from_utf8(&buffer[..size]).ok()?);
    Some(fs::canonicalize(&path).unwrap_or(path))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_executable(_pid: u32) -> Option<PathBuf> {
    None
}

/// Numeric `X.Y.Z` comparison; anything unparsable sorts lowest.
pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |v: &str| -> Vec<u64> {
        v.trim()
            .split(['.', '-', '+'])
            .take(3)
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    parse(a).cmp(&parse(b))
}

/// Environment the gateway carries that must not reach herdr-core and, through
/// it, every shell the user opens there: the gateway's own and its service
/// manager's variables, and any terminal context the gateway was started in.
fn gateway_private(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    ["MUQUN_", "HERDR_", "HC_", "TMUX", "LISTEN_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || matches!(
            name.as_ref(),
            "INVOCATION_ID"
                | "JOURNAL_STREAM"
                | "SYSTEMD_EXEC_PID"
                | "NOTIFY_SOCKET"
                | "MANAGERPID"
        )
}

fn server_command(binary: &Path, socket: &Path, env: &[(&str, &Path)]) -> Command {
    let mut cmd = Command::new(binary);
    for (name, _) in std::env::vars_os() {
        if gateway_private(&name) {
            cmd.env_remove(name);
        }
    }
    for (name, value) in env {
        cmd.env(name, value);
    }
    cmd.env("HC_SESSION", SESSION)
        .env("HC_SOCKET", socket)
        .env("HC_QUIET_MS", QUIET_MS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0);
    if let Some(home) = dirs::home_dir() {
        cmd.current_dir(home);
    }
    cmd
}

/// Run a herdr-core command to completion within `timeout`. Its stderr goes to
/// an unnamed temporary file, never a pipe: the server it starts may inherit
/// the descriptor and would hold a pipe open for good.
/// Run `script` (`sh -c`) as a child of this gateway's terminal server on
/// `socket` (`herdr-core exec`) and return what it printed. On macOS what it
/// does is attributed to the terminal service, as a command in a terminal is.
pub(crate) fn exec_in_server(
    socket: &Path,
    root: &Path,
    script: &str,
    timeout: Duration,
) -> anyhow::Result<String> {
    use std::io::{Read as _, Seek as _};
    // Never let `exec` start a server of its own.
    anyhow::ensure!(
        probe(socket)?.is_some(),
        "the terminal service is not running"
    );
    let binary = materialise(root)?;
    let mut stdout = tempfile::tempfile()?;
    let mut cmd = server_command(&binary, socket, &[]);
    cmd.arg("exec").arg(script).stdout(stdout.try_clone()?);
    // The script's exit code is its own business; only a failure to run matters.
    let _ = run(&mut cmd, timeout);
    let mut text = String::new();
    stdout.rewind()?;
    stdout.read_to_string(&mut text)?;
    Ok(text)
}

fn run(cmd: &mut Command, timeout: Duration) -> anyhow::Result<()> {
    let mut stderr = tempfile::tempfile()?;
    cmd.stderr(stderr.try_clone()?);
    let mut child = cmd.spawn().context("could not run herdr-core")?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("herdr-core did not finish within {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if status.success() {
        return Ok(());
    }
    use std::io::{Read as _, Seek as _};
    let mut detail = String::new();
    let _ = stderr.rewind();
    let _ = (&mut stderr).take(4096).read_to_string(&mut detail);
    anyhow::bail!("herdr-core exited with {status}: {}", detail.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retired socket is followed only while it is positively held; a
    /// passing failure uses the default socket without giving the old one
    /// up, and once it is certainly empty the default is used for good.
    #[test]
    fn a_retired_socket_is_kept_only_while_it_holds_terminals() {
        let moved = std::sync::atomic::AtomicBool::new(false);
        let default = PathBuf::from("/private/default/hc.sock");
        let choose = |path: &str, found: Retired| {
            retired_socket_choice(Path::new(path), default.clone(), &moved, |_| found)
        };
        assert_eq!(
            choose("/old/held.sock", Retired::Held),
            Path::new("/old/held.sock")
        );
        assert_eq!(choose("/old/unsure.sock", Retired::Unknown), default);
        assert_eq!(
            choose("/old/held-again.sock", Retired::Held),
            Path::new("/old/held-again.sock"),
            "an unknown answer did not give it up"
        );
        assert_eq!(choose("/old/empty.sock", Retired::Gone), default);
        assert_eq!(
            choose("/old/refilled.sock", Retired::Held),
            default,
            "moved for good"
        );
    }

    /// An in-process stand-in for a terminal server on `socket` (its peer
    /// pid is this process's, which tests count as the gateway's own):
    /// answers `hello`, and `terminal.list` with `terminals`, or garbage.
    fn stand_in(socket: &Path, terminals: Value, garbage: bool) {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .is_err()
                {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = if garbage {
                    "not json".to_owned()
                } else if request["method"] == "terminal.list" {
                    json!({"jsonrpc": "2.0", "id": 1, "result": {"terminals": terminals}})
                        .to_string()
                } else {
                    json!({"jsonrpc": "2.0", "id": 1,
                           "result": {"version": "0.1.22", "generation": PROTOCOL_GENERATION}})
                    .to_string()
                };
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });
    }

    /// What a retired socket holds, through the real checks: the directory's
    /// privacy, the kernel's view of who listens, and what the server lists.
    #[test]
    fn a_retired_socket_is_held_only_by_this_gateways_own_server_with_terminals() {
        let root = scratch();
        let binaries = root.path().join("bin");
        fs::create_dir_all(&binaries).unwrap();
        let place = |name: &str| {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            dir.join("hc.sock")
        };
        let live = json!([{"id": "t1", "state": "live"}]);

        let held = place("held");
        stand_in(&held, live.clone(), false);
        assert_eq!(retired_state(&held, &binaries), Retired::Held);

        // The same server behind a symlinked directory is never used.
        let link = root.path().join("link");
        std::os::unix::fs::symlink(held.parent().unwrap(), &link).unwrap();
        assert_eq!(
            retired_state(&link.join("hc.sock"), &binaries),
            Retired::Gone
        );

        let empty = place("empty");
        stand_in(&empty, json!([{"id": "t2", "state": "exited"}]), false);
        assert_eq!(retired_state(&empty, &binaries), Retired::Empty);

        let garbled = place("garbled");
        stand_in(&garbled, live.clone(), true);
        assert_eq!(retired_state(&garbled, &binaries), Retired::Unknown);

        assert_eq!(retired_state(&place("nothing"), &binaries), Retired::Gone);

        // Another executable listening there (python, not this gateway's
        // copy under `binaries`) is not adopted, whatever it would answer.
        let foreign = place("foreign");
        let mut python = Command::new("python3")
            .args([
                "-c",
                "import socket,sys,time\ns=socket.socket(socket.AF_UNIX)\ns.bind(sys.argv[1])\ns.listen()\nprint('up',flush=True)\ntime.sleep(60)",
            ])
            .arg(&foreign)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut up = String::new();
        BufReader::new(python.stdout.take().unwrap())
            .read_line(&mut up)
            .unwrap();
        assert_eq!(up.trim(), "up");
        assert_eq!(retired_state(&foreign, &binaries), Retired::Gone);
        let _ = python.kill();
        let _ = python.wait();
    }

    /// Under `/tmp` itself: socket paths built in it must stay short.
    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("mq-hcs-")
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[test]
    fn a_tampered_or_missing_copy_is_written_again() {
        let scratch = scratch();
        let root = scratch.path().join("herdr-core");
        let bytes = b"#!/bin/sh\necho hc 9.9.9\n";
        let sha = crate::hex(Sha256::digest(bytes).as_slice());
        let path = materialise_bytes(&root, "9.9.9", bytes, &sha).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o755);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );

        fs::write(&path, b"tampered").unwrap();
        let again = materialise_bytes(&root, "9.9.9", bytes, &sha).unwrap();
        assert_eq!(fs::read(&again).unwrap(), bytes);

        fs::remove_file(&again).unwrap();
        materialise_bytes(&root, "9.9.9", bytes, &sha).unwrap();
        assert_eq!(fs::read(&again).unwrap(), bytes);
    }

    #[test]
    fn the_socket_directory_fails_closed() {
        let scratch = scratch();
        let base = scratch.path();
        // Ours and too open: tightened, then used.
        let open = base.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        let socket = default_socket_in(Some(&open), None).unwrap();
        assert_eq!(socket, open.join("muqun-gateway/hc.sock"));
        private_dir(&open.join("muqun-gateway")).unwrap();

        // A symlink planted where the directory should be is refused, not followed.
        let elsewhere = base.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let planted = base.join("planted");
        fs::create_dir(&planted).unwrap();
        std::os::unix::fs::symlink(&elsewhere, planted.join("muqun-gateway")).unwrap();
        assert!(default_socket_in(Some(&planted), None).is_err());
        assert!(session_socket(planted.join("muqun-gateway/hc.sock").to_str().unwrap()).is_err());

        // A path too long for a Unix socket falls through to the state dir.
        let long = base.join("x".repeat(90));
        fs::create_dir(&long).unwrap();
        let state = base.join("state");
        fs::create_dir(&state).unwrap();
        assert_eq!(
            default_socket_in(Some(&long), Some(&state)).unwrap(),
            state.join("herdr-core/run/hc.sock")
        );
    }
}
