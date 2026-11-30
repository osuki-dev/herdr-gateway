//! Which kept terminals this desktop's tabs are, across launches
//! (`<state>/terminal-tabs.json`).
//!
//! Every local client shares the gateway device `local-desktop`, so the
//! gateway's listing alone cannot say which terminals are this desktop's
//! tabs: a launch reattaches only the ids saved here that the gateway still
//! lists with origin `desktop`. A phone's, a task's or another client's
//! terminal is never adopted.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::gateway_pty::{self, Credentials};

/// One tab's kept terminal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeptTab {
    pub terminal_id: String,
    /// The paired computer whose Gateway runs it; `None` for this computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional editor-tab metadata so a kept Neovim tab can be reused via its
    /// exact RPC socket after Desktop restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_ipc: Option<String>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    #[serde(default)]
    tabs: Vec<KeptTab>,
}

/// Where the tabs are kept; `None` in tests, which never touch the real
/// state directory.
pub fn file() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(
        crate::platform::directories()
            .ok()?
            .1
            .join("terminal-tabs.json"),
    )
}

pub fn load(path: &Path) -> Vec<KeptTab> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
        .map(|saved| saved.tabs)
        .unwrap_or_default()
}

/// Write `tabs` off the caller's thread; writes land in the order given.
pub fn save(path: PathBuf, tabs: Vec<KeptTab>) {
    static WRITES: Mutex<()> = Mutex::new(());
    std::thread::spawn(move || {
        let _turn = WRITES.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(body) = serde_json::to_vec_pretty(&Saved { tabs }) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&tmp, body))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(err) = written {
            tracing::warn!(file = %path.display(), "could not keep the terminal tabs: {err}");
        }
    });
}

/// Of `saved` (all on one gateway), the tabs to reattach: those the
/// gateway lists now as this device's terminals with origin `desktop`.
/// `Err` when it cannot say (no gateway, no kept terminals right now, a
/// failed listing): then none is reattached and none is forgotten.
pub async fn restorable(
    credentials: &Credentials,
    saved: Vec<KeptTab>,
) -> Result<Vec<KeptTab>, String> {
    let gateway = credentials().ok_or_else(|| "Gateway is not running".to_owned())?;
    let listed = gateway_pty::list_desktop_terminals(&gateway)
        .await?
        .ok_or_else(|| "Gateway does not offer kept terminals right now".to_owned())?;
    Ok(saved
        .into_iter()
        .filter(|tab| listed.iter().any(|t| t.terminal_id == tab.terminal_id))
        .collect())
}
