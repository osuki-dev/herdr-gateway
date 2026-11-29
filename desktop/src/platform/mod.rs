//! Where Muqun Desktop keeps its files, and how it shares the machine with a
//! gateway service.

pub mod coexist;
pub mod dialogs;
pub mod editors;
pub mod filesearch;
pub mod fonts;
pub mod gateway_bootstrap;
pub mod installer;
pub mod instance;
pub mod keys;
pub mod media;
pub mod mic;
pub mod notify;
pub mod paired_devices;
pub mod pairing;
pub mod pairing_invite;
#[cfg(target_os = "linux")]
mod plugin_picker_linux;
pub(crate) mod plugin_webview;
pub mod pty;
pub mod secrets;
pub mod shell;
pub mod shutdown;
pub mod tray;
pub mod update;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Write `bytes` to `path` atomically using a sibling temporary file + `sync_all` + rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Write secret/credential `bytes` to `path` atomically with `0700` parent
/// directory and `0600` owner-only file permissions on Unix.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no parent directory", path.display()),
        )
    })?;
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
pub fn unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Open `path` in the OS default text/code editor or handler, detached.
pub fn open_in_editor(path: &Path) -> anyhow::Result<()> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if editors::try_open_editor(&abs)? {
            return Ok(());
        }
    }
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(target_os = "windows")]
    let opener = "explorer";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let opener = "xdg-open";

    let mut child = Command::new(opener)
        .arg(&abs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| anyhow::anyhow!("could not open {} with {opener}: {err}", abs.display()))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Apply native window chrome without platform branches in the UI.
pub fn configure_window<S: 'static>(app: rune::App<S>) -> rune::App<S> {
    #[cfg(target_os = "macos")]
    {
        app.titlebar(rune::Titlebar::new(64.0))
            .macos_window(rune::MacWindowOptions::default().shadow(false))
    }
    #[cfg(not(target_os = "macos"))]
    {
        app
    }
}

/// The product's directory name. Deliberately not the gateway's: the gateway
/// owns `muqun-gateway/` through its state lock, and a second owner there
/// would push it off the phones it is serving (architecture §4).
pub const DIR_NAME: &str = "muqun-desktop";

/// The configuration and state directories, platform-standard:
/// `~/.config/muqun-desktop` and `~/.local/share/muqun-desktop` on Linux,
/// `~/Library/Application Support/muqun-desktop` (both) on macOS, and
/// `%APPDATA%` / `%LOCALAPPDATA%` on Windows.
pub fn directories() -> anyhow::Result<(PathBuf, PathBuf)> {
    let config = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("this system names no configuration directory"))?
        .join(DIR_NAME);
    let state = dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .ok_or_else(|| anyhow::anyhow!("this system names no data directory"))?
        .join(DIR_NAME);
    Ok((config, state))
}

/// Whether the window is made see-through, so the sidebar and the main card
/// float on the desktop and the frame around them shows what is behind the
/// window. Linux compositors draw that, Hyprland and KWin blurred, which
/// costs the app nothing; macOS uses native materials inside this transparent
/// surface. Under reduce transparency the app paints the frame solid anyway.
pub fn see_through_window() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

/// The external runtimes Desktop manages itself: Bun, for plugins. (Its
/// terminals run in Muqun Gateway, which carries its own.)
pub fn plugin_runtimes() -> Vec<muqun_gateway::platform::runtimes::RuntimeStatus> {
    use muqun_gateway::platform::runtimes;
    vec![runtimes::probe(runtimes::RuntimeKind::Bun, None)]
}

/// Whether this build is running on macOS.
pub fn is_macos() -> bool {
    cfg!(target_os = "macos")
}

/// Package-owned extensions stay separate from the user's custom plugins.
pub fn bundled_plugin_dirs() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(executable) = std::env::current_exe() {
        if let Some(prefix) = executable.parent().and_then(std::path::Path::parent) {
            #[cfg(target_os = "macos")]
            paths.push(prefix.join("Resources/bundled-plugins"));
            paths.push(prefix.join("share/muqun-desktop/bundled-plugins"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        paths.push(PathBuf::from("/usr/share/muqun-desktop/plugins"));
        paths.push(PathBuf::from("/usr/local/share/muqun-desktop/plugins"));
    }
    paths
}

/// What the window's own controls take at the titlebar's leading edge:
/// macOS's traffic lights, as Rune reports them. Elsewhere nothing sits
/// there (a headless render still reports the Mac's, so ignore it).
pub fn titlebar_inset(reported: f32) -> f32 {
    if is_macos() {
        reported
    } else {
        0.0
    }
}
